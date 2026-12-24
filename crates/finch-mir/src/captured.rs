//! Which objects does a new task capture itself?
//!
//! A `par let` or `scope.spawn` hands its captures to another processor.
//! Every retain and release writes the object's reference count, so two such
//! objects in one cache line slow their tasks down although the tasks share
//! nothing. The back end gives each of them a line of its own.
//!
//! A class is described once and is marked as a whole. A closure and a boxed
//! trait value have one description for each place that makes them. Their
//! values are followed from the spawn back to these places, so an unrelated
//! closure of the same type stays small. Objects behind a capture, elements
//! of a captured collection and messages to an actor are not marked: there
//! can be a million of them, and tasks rarely retain them all the time.
//!
//! The result changes only how much memory an object takes. A place that is
//! missed costs time and never correctness.

use std::collections::{HashMap, HashSet};

use crate::ir::term::Publication;
use crate::ir::{
    ClassId, ClassKind, FuncId, LocalId, MirCallee, MirConst, MirFunction, MirModule, MirType,
    Operand, Place, Projection, Rvalue, StatementKind, TerminatorKind, TraitId, WitnessTableId,
};

/// The objects that some task of a module captures itself.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TaskCaptures {
    /// Ordinary classes, actors and mutexes.
    pub classes: HashSet<ClassId>,
    /// Closure literals, by the function that runs them.
    pub closures: HashSet<FuncId>,
    /// Boxed trait values, by the witness table of the box.
    pub boxes: HashSet<WitnessTableId>,
}

/// What a closure or a trait value is called, without its `Send` mark.
#[derive(Clone, PartialEq, Eq, Hash)]
enum Signature {
    Closure(Vec<MirType>, MirType),
    Existential(Vec<TraitId>),
}

impl Signature {
    fn of(ty: &MirType) -> Option<Self> {
        match ty {
            MirType::Closure { params, ret, .. } => {
                Some(Self::Closure(params.clone(), (**ret).clone()))
            }
            MirType::Existential { traits, .. } => Some(Self::Existential(traits.clone())),
            _ => None,
        }
    }
}

/// Somewhere that a closure or a trait value can be.
#[derive(Clone, PartialEq, Eq, Hash)]
enum Holder {
    /// A local, a parameter, or the result at [`LocalId::RETURN_PLACE`].
    Local(FuncId, LocalId),
    /// What a closure literal captures at this position.
    Capture(FuncId, usize),
    /// A field, a collection or a call that is not known here. All values
    /// of one signature meet in it.
    Elsewhere(Signature),
}

/// What a spawn does with a value.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Use {
    /// The task runs this closure, so it captures what the closure captures.
    /// The closure itself has one owner.
    Body,
    /// The task captures the value.
    Capture,
}

/// A place in the program that makes a closure or a trait value.
#[derive(Clone)]
enum Maker {
    Closure(FuncId, Vec<MirType>),
    Trait(WitnessTableId),
}

impl TaskCaptures {
    /// Look at every spawn of a complete module.
    pub fn of(module: &MirModule) -> Self {
        let mut search = Search {
            module,
            sources: HashMap::new(),
            makers: HashMap::new(),
            reached: HashSet::new(),
            pending: Vec::new(),
            found: Self::default(),
        };
        for function in &module.functions {
            search.spawns(function);
        }
        // Most small programs start no task and need no more than that.
        if !search.pending.is_empty() {
            for function in &module.functions {
                search.flow(function);
            }
            search.indirect_calls();
            search.follow();
        }
        search.found
    }
}

struct Search<'a> {
    module: &'a MirModule,
    /// Where the value in a holder can come from.
    sources: HashMap<Holder, Vec<Holder>>,
    makers: HashMap<Holder, Vec<Maker>>,
    reached: HashSet<(Holder, Use)>,
    pending: Vec<(Holder, Use)>,
    found: TaskCaptures,
}

impl Search<'_> {
    fn spawns(&mut self, function: &MirFunction) {
        for block in &function.blocks {
            let Some(TerminatorKind::Call { callee, args, .. }) =
                block.terminator.as_ref().map(|end| &end.kind)
            else {
                continue;
            };
            let Some(spawn @ Publication::Spawn) = callee.publication() else {
                continue;
            };
            for (index, operand) in args.iter().enumerate() {
                if !spawn.contains(index) {
                    continue;
                }
                if let Some(ty) = self.module.operand_ty(function, operand) {
                    let holder = self.holder(function, operand);
                    let role = if spawn.is_callback(index) {
                        Use::Body
                    } else {
                        Use::Capture
                    };
                    self.capture(&ty, holder, role, &mut HashSet::new());
                }
            }
        }
    }

    /// A task has a value of this type. Look through values without a
    /// reference count of their own, and not into an object.
    fn capture(
        &mut self,
        ty: &MirType,
        holder: Option<Holder>,
        role: Use,
        seen: &mut HashSet<MirType>,
    ) {
        match ty {
            MirType::Class(id) => {
                // Cells, cursors and join slots belong to one task at a time.
                let class = self.module.class_def(*id);
                if class.is_some_and(|class| {
                    use ClassKind::{Actor, MutexStorage, User};
                    matches!(class.kind, User | Actor | MutexStorage)
                }) {
                    self.found.classes.insert(*id);
                }
            }
            MirType::Closure { .. } | MirType::Existential { .. } => {
                let holder = holder.or_else(|| Signature::of(ty).map(Holder::Elsewhere));
                if let Some(holder) = holder {
                    self.reach(holder, role);
                }
            }
            MirType::Tuple(_) | MirType::Struct(_) | MirType::Enum(_) => {
                if !seen.insert(ty.clone()) {
                    return;
                }
                let module = self.module;
                let mut part = |ty: &MirType| self.capture(ty, None, Use::Capture, seen);
                match ty {
                    MirType::Tuple(parts) => parts.iter().for_each(part),
                    MirType::Struct(id) => {
                        let fields = module.struct_def(*id).map(|def| &def.fields);
                        fields.into_iter().flatten().for_each(|f| part(&f.ty));
                    }
                    MirType::Enum(id) => {
                        let cases = module.enum_def(*id).map(|def| &def.variants);
                        let payloads = cases.into_iter().flatten().flat_map(|case| &case.fields);
                        payloads.for_each(part);
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    fn reach(&mut self, holder: Holder, role: Use) {
        if self.reached.insert((holder.clone(), role)) {
            self.pending.push((holder, role));
        }
    }

    /// Where this closure or trait value is. Other values have no holder.
    fn holder(&self, function: &MirFunction, operand: &Operand) -> Option<Holder> {
        self.place(function, operand.place()?)
    }

    fn place(&self, function: &MirFunction, place: &Place) -> Option<Holder> {
        let signature = Signature::of(self.module.place_ty_ref(function, place)?)?;
        if let Some(local) = place.whole() {
            return Some(Holder::Local(function.id, local));
        }
        if let [Projection::ClassField(index)] = place.projections[..]
            && function.params.first() == Some(&place.local)
            && let Some(MirType::Class(id)) = function.local_decl(place.local).map(|l| &l.ty)
            && let Some(class) = self.module.class_def(*id)
            && class.kind == ClassKind::ClosureEnv
        {
            return Some(Holder::Capture(function.id, index));
        }
        Some(Holder::Elsewhere(signature))
    }

    fn moves(&mut self, from: Option<Holder>, to: Option<Holder>) {
        if let (Some(from), Some(to)) = (from, to)
            && from != to
        {
            self.sources.entry(to).or_default().push(from);
        }
    }

    /// The value goes where nobody follows it.
    fn leaves(&mut self, function: &MirFunction, operand: &Operand) {
        if let Some(place) = operand.place()
            && let Some(ty) = self.module.place_ty_ref(function, place)
            && let Some(signature) = Signature::of(ty)
        {
            let from = self.place(function, place);
            self.moves(from, Some(Holder::Elsewhere(signature)));
        }
    }

    fn flow(&mut self, function: &MirFunction) {
        for block in &function.blocks {
            for statement in &block.statements {
                if let StatementKind::Assign { dest, value } = &statement.kind {
                    self.assign(function, dest, value);
                }
            }
            if let Some(end) = &block.terminator {
                self.end(function, &end.kind);
            }
        }
    }

    fn assign(&mut self, function: &MirFunction, dest: &Place, value: &Rvalue) {
        match value {
            Rvalue::Use(operand) => {
                let from = self.holder(function, operand);
                let to = self.place(function, dest);
                self.moves(from, to);
            }
            Rvalue::AllocClosure { func, captures } => {
                let mut types = Vec::with_capacity(captures.len());
                for (index, operand) in captures.iter().enumerate() {
                    let from = self.holder(function, operand);
                    self.moves(from, Some(Holder::Capture(*func, index)));
                    types.extend(self.module.operand_ty(function, operand));
                }
                if let Some(to) = self.place(function, dest) {
                    let made = Maker::Closure(*func, types);
                    self.makers.entry(to).or_default().push(made);
                }
                self.called_from_elsewhere(*func);
            }
            Rvalue::BoxExistential { operand, witness } => {
                self.leaves(function, operand);
                if let Some(to) = self.place(function, dest) {
                    let made = Maker::Trait(*witness);
                    self.makers.entry(to).or_default().push(made);
                }
            }
            _ => value.for_each_operand(|operand| self.leaves(function, operand)),
        }
    }

    fn end(&mut self, function: &MirFunction, end: &TerminatorKind) {
        let TerminatorKind::Call {
            callee, args, dest, ..
        } = end
        else {
            return;
        };
        let known = match callee {
            MirCallee::Direct(id) => Some(*id),
            MirCallee::Witness { table, slot } => {
                let table = self.module.witness_table(*table);
                table.and_then(|table| table.methods.get(*slot).copied())
            }
            _ => None,
        };
        let known = known.and_then(|id| self.module.function(id));
        for (index, operand) in args.iter().enumerate() {
            if let Operand::Const(MirConst::FnPtr(id)) = operand {
                self.called_from_elsewhere(*id);
            }
            match known.and_then(|target| Some((target.id, *target.params.get(index)?))) {
                Some((target, param)) => {
                    let from = self.holder(function, operand);
                    self.moves(from, Some(Holder::Local(target, param)));
                }
                None => self.leaves(function, operand),
            }
        }
        if let Some(dest) = dest
            && let Some(ty) = self.module.place_ty_ref(function, dest)
            && let Some(signature) = Signature::of(ty)
        {
            let from = match known {
                Some(target) => Holder::Local(target.id, LocalId::RETURN_PLACE),
                None => Holder::Elsewhere(signature),
            };
            let to = self.place(function, dest);
            self.moves(Some(from), to);
        }
    }

    /// Methods behind a trait value are called without a known caller.
    fn indirect_calls(&mut self) {
        for table in &self.module.witness_tables {
            for method in &table.methods {
                self.called_from_elsewhere(*method);
            }
        }
    }

    fn called_from_elsewhere(&mut self, id: FuncId) {
        let Some(function) = self.module.function(id) else {
            return;
        };
        for param in &function.params {
            let ty = function.local_decl(*param).map(|local| &local.ty);
            if let Some(signature) = ty.and_then(Signature::of) {
                let from = Holder::Elsewhere(signature);
                self.moves(Some(from), Some(Holder::Local(id, *param)));
            }
        }
        if let Some(signature) = Signature::of(&function.return_ty) {
            let from = Holder::Local(id, LocalId::RETURN_PLACE);
            self.moves(Some(from), Some(Holder::Elsewhere(signature)));
        }
    }

    fn follow(&mut self) {
        while let Some((holder, role)) = self.pending.pop() {
            for from in self.sources.get(&holder).cloned().unwrap_or_default() {
                self.reach(from, role);
            }
            for maker in self.makers.get(&holder).cloned().unwrap_or_default() {
                match maker {
                    Maker::Closure(func, captures) => {
                        // A body is the property of its task. Nobody else
                        // writes its count while the task runs.
                        if role == Use::Capture {
                            self.found.closures.insert(func);
                        } else {
                            for (index, ty) in captures.iter().enumerate() {
                                let holder = Holder::Capture(func, index);
                                self.capture(ty, Some(holder), Use::Capture, &mut HashSet::new());
                            }
                        }
                    }
                    Maker::Trait(id) => {
                        self.found.boxes.insert(id);
                        // A box around an object is that object.
                        let table = self.module.witness_table(id);
                        if let Some(ty @ MirType::Class(_)) = table.map(|t| &t.concrete_ty) {
                            self.capture(ty, None, role, &mut HashSet::new());
                        }
                    }
                }
            }
        }
    }
}
