//! What a call can do while a field of an object has no value.
//!
//! [`super::taken`] asks this for each call that runs meanwhile. The search
//! starts at the call and follows the finished code: calls, `drop` methods
//! behind a release, the methods of keys, and closures from the place where
//! they are made to the place where they are called. It goes forward with the
//! actual closures. The pass that empties fields sums up each function first
//! and shares no code with this, so a mistake there is noticed here.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use finch_abi::symbols;

use crate::ir::{
    BlockId, ClassId, ClassKind, FuncId, LocalId, MirCallee, MirConst, MirFunction, MirModule,
    MirType, Operand, Place, Projection, Rvalue, StatementKind, TerminatorKind,
};

pub(super) type Field = (ClassId, usize);

/// The closures that a value can be.
#[derive(Clone, Default)]
struct Known {
    bodies: BTreeSet<FuncId>,
    others: bool,
}

impl Known {
    fn anything() -> Self {
        Self {
            bodies: BTreeSet::new(),
            others: true,
        }
    }

    fn add(&mut self, more: &Self) -> bool {
        let before = (self.bodies.len(), self.others);
        self.bodies.extend(&more.bodies);
        self.others |= more.others;
        before != (self.bodies.len(), self.others)
    }
}

/// Where a function finds a closure that it did not make.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Input {
    Parameter(FuncId, usize),
    Captured(FuncId, usize),
}

/// What is wrong with a call.
pub(super) type Refusal = String;

pub(super) struct Search<'a> {
    module: &'a MirModule,
    fields: BTreeSet<Field>,
    inputs: BTreeMap<Input, Known>,
    pending: BTreeSet<FuncId>,
    seen: BTreeSet<FuncId>,
}

/// Something that runs while the fields have no value.
pub(super) enum Event<'e> {
    Call(&'e MirCallee, &'e [Operand]),
    /// The value in this place loses an owner.
    End(&'e Place),
}

/// Whether `event` in `func` leaves `fields` alone and comes back.
pub(super) fn check(
    module: &MirModule,
    func: &MirFunction,
    event: &Event<'_>,
    fields: BTreeSet<Field>,
) -> Result<(), Refusal> {
    let mut search = Search {
        module,
        fields,
        inputs: BTreeMap::new(),
        pending: BTreeSet::new(),
        seen: BTreeSet::new(),
    };
    // Nobody looks at the callers of this function.
    let locals = search.locals(func, &|_| Known::anything());
    let value = |place: &Place| held(module, func, &locals, place, &|_| Known::anything());
    for stmt in func.blocks.iter().flat_map(|block| &block.statements) {
        search.captures(module, func, &stmt.kind, &value);
    }
    match event {
        Event::Call(callee, args) => search.call(func, callee, args, &value)?,
        Event::End(place) => search.ends(module.place_ty(func, place).as_ref()),
    }
    while let Some(next) = search.pending.pop_first() {
        search.seen.insert(next);
        search.function(next)?;
    }
    Ok(())
}

/// The closure in `place`, with what the locals hold and `input` for the rest.
fn held(
    module: &MirModule,
    func: &MirFunction,
    locals: &BTreeMap<LocalId, Known>,
    place: &Place,
    input: &dyn Fn(Input) -> Known,
) -> Known {
    match place.projections.as_slice() {
        [] => locals.get(&place.local).cloned().unwrap_or_default(),
        [Projection::ClassField(index)]
            if func.params.first() == Some(&place.local)
                && func.local_decl(place.local).is_some_and(|decl| {
                    matches!(&decl.ty, MirType::Class(id) if module
                        .class_def(*id)
                        .is_some_and(|class| class.kind == ClassKind::ClosureEnv))
                }) =>
        {
            input(Input::Captured(func.id, *index))
        }
        _ => Known::anything(),
    }
}

impl Search<'_> {
    fn input(&self, input: Input) -> Known {
        self.inputs.get(&input).cloned().unwrap_or_default()
    }

    fn add(&mut self, input: Input, known: &Known) {
        if self.inputs.entry(input).or_default().add(known) {
            let (Input::Parameter(func, _) | Input::Captured(func, _)) = input;
            // What it does with this one is not known yet.
            if self.seen.remove(&func) {
                self.pending.insert(func);
            }
        }
    }

    fn run(&mut self, func: FuncId) {
        if !self.seen.contains(&func) {
            self.pending.insert(func);
        }
    }

    /// Every closure that a local holds at some time.
    fn locals(
        &self,
        func: &MirFunction,
        input: &dyn Fn(Input) -> Known,
    ) -> BTreeMap<LocalId, Known> {
        let mut locals = BTreeMap::new();
        for (index, param) in func.params.iter().enumerate() {
            if func.local_decl(*param).is_some_and(|p| p.ty.is_closure()) {
                locals.insert(*param, input(Input::Parameter(func.id, index)));
            }
        }
        loop {
            let mut changed = false;
            let mut add = |locals: &mut BTreeMap<_, Known>, to: LocalId, known: &Known| {
                if func.local_decl(to).is_some_and(|decl| decl.ty.is_closure()) {
                    changed |= locals.entry(to).or_default().add(known);
                }
            };
            for block in &func.blocks {
                for stmt in &block.statements {
                    let StatementKind::Assign { dest, value } = &stmt.kind else {
                        continue;
                    };
                    let Some(to) = dest.whole() else { continue };
                    let known = match value {
                        Rvalue::AllocClosure { func, .. } => Known {
                            bodies: BTreeSet::from([*func]),
                            others: false,
                        },
                        Rvalue::Use(Operand::Copy(from) | Operand::Move(from))
                        | Rvalue::Take(from) => held(self.module, func, &locals, from, input),
                        _ => Known::anything(),
                    };
                    add(&mut locals, to, &known);
                }
                let term = block.terminator.as_ref().map(|term| &term.kind);
                if let Some(TerminatorKind::Call { dest: Some(to), .. }) = term
                    && let Some(to) = to.whole()
                {
                    add(&mut locals, to, &Known::anything());
                }
            }
            if !changed {
                return locals;
            }
        }
    }

    fn captures(
        &mut self,
        module: &MirModule,
        func: &MirFunction,
        stmt: &StatementKind,
        value: &dyn Fn(&Place) -> Known,
    ) {
        if let StatementKind::Assign {
            value:
                Rvalue::AllocClosure {
                    func: body,
                    captures,
                },
            ..
        } = stmt
        {
            for (index, captured) in captures.iter().enumerate() {
                if let Some(known) = closure(module, func, captured, value) {
                    self.add(Input::Captured(*body, index), &known);
                }
            }
        }
    }

    fn function(&mut self, id: FuncId) -> Result<(), Refusal> {
        let module = self.module;
        let func = module.function(id).ok_or("calls an unknown function")?;
        let refuse = |what: &str| Err(format!("{what} in `{}`", func.symbol));
        if func.actor_guard.is_some() || !func.exit_actions.is_empty() {
            return refuse("waits or cleans up");
        }
        let input = |of: Input| self.input(of);
        let locals = self.locals(func, &input);
        let inputs = self.inputs.clone();
        let input = move |of: Input| inputs.get(&of).cloned().unwrap_or_default();
        let value = |place: &Place| held(module, func, &locals, place, &input);
        // A cancellation waits and nothing fails, so these exits are not taken.
        let mut reached = BTreeSet::new();
        let mut blocks = vec![BlockId::ENTRY];
        while let Some(at) = blocks.pop() {
            let Some(block) = func.block(at).filter(|_| reached.insert(at)) else {
                continue;
            };
            let mut looks = false;
            for stmt in &block.statements {
                stmt.kind
                    .for_each_place(|place| looks |= self.names(func, place));
                self.captures(module, func, &stmt.kind, &value);
                if let StatementKind::RcDec { place, .. } = &stmt.kind {
                    self.ends(module.place_ty(func, place).as_ref());
                }
            }
            let Some(term) = &block.terminator else {
                continue;
            };
            term.kind
                .for_each_place(|place| looks |= self.names(func, place));
            if looks {
                return refuse("looks at the field");
            }
            match &term.kind {
                TerminatorKind::Call {
                    callee,
                    args,
                    ok,
                    err: None,
                    ..
                } => {
                    self.call(func, callee, args, &value)?;
                    blocks.push(*ok);
                }
                TerminatorKind::Call { .. }
                | TerminatorKind::PropagateError { .. }
                | TerminatorKind::PropagateCancel => return refuse("can fail or stop"),
                other => blocks.extend(other.successors()),
            }
        }
        Ok(())
    }

    /// Whether a place goes through one of the fields, in any object.
    fn names(&self, func: &MirFunction, place: &Place) -> bool {
        fields(self.module, func, place).any(|field| self.fields.contains(&field))
    }

    fn call(
        &mut self,
        func: &MirFunction,
        callee: &MirCallee,
        args: &[Operand],
        value: &dyn Fn(&Place) -> Known,
    ) -> Result<(), Refusal> {
        let module = self.module;
        let refuse = |what: &str| Err(format!("{what} in `{}`", func.symbol));
        let given: Vec<_> = args
            .iter()
            .map(|arg| closure(module, func, arg, value))
            .collect();
        let direct = match callee {
            MirCallee::Direct(id) => Some(*id),
            MirCallee::Witness { table, slot } => module
                .witness_table(*table)
                .and_then(|table| table.methods.get(*slot).copied()),
            _ => None,
        };
        if let Some(id) = direct {
            for (index, known) in given.iter().enumerate() {
                if let Some(known) = known {
                    self.add(Input::Parameter(id, index), known);
                }
            }
            self.run(id);
            return Ok(());
        }
        match callee {
            MirCallee::Closure(place) => {
                let called = value(place);
                if called.others {
                    return refuse("calls an unknown closure");
                }
                for body in called.bodies {
                    // The environment comes first.
                    for (index, known) in given.iter().enumerate() {
                        if let Some(known) = known {
                            self.add(Input::Parameter(body, index + 1), known);
                        }
                    }
                    self.run(body);
                }
                Ok(())
            }
            MirCallee::Runtime(_) | MirCallee::Builtin(_) => {
                let returns = [symbols::RT_POLL_CHECK, symbols::RT_SCOPE_DRAIN];
                let held_back = callee.runtime_name().is_some_and(|n| returns.contains(&n));
                if callee.may_block_or_suspend() && !held_back {
                    return refuse("waits");
                }
                for (arg, known) in args.iter().zip(&given) {
                    if matches!(arg, Operand::Const(MirConst::FnPtr(_))) {
                        return refuse("gives a function to the runtime");
                    }
                    if let Some(known) = known {
                        if known.others {
                            return refuse("gives an unknown closure to the runtime");
                        }
                        for &body in &known.bodies {
                            let params = module.function(body).map_or(0, |f| f.params.len());
                            for index in 0..params {
                                self.add(Input::Parameter(body, index), &Known::anything());
                            }
                            self.run(body);
                        }
                    }
                    let ty = module.operand_ty(func, arg);
                    if let Some(MirType::Dict(key, _) | MirType::Set(key)) = &ty
                        && let Some(&(hash, equals)) = module.key_callbacks.get(&**key)
                    {
                        self.run(hash);
                        self.run(equals);
                    }
                    // It releases what it removes from a collection.
                    self.ends(ty.as_ref());
                }
                Ok(())
            }
            _ => refuse("calls something unknown"),
        }
    }

    /// Run every `drop` method that the end of such a value can reach.
    fn ends(&mut self, ty: Option<&MirType>) {
        let module = self.module;
        let mut open: Vec<_> = ty.into_iter().collect();
        let mut looked = HashSet::new();
        while let Some(ty) = open.pop() {
            if !looked.insert(ty) {
                continue;
            }
            match ty {
                MirType::Array(item) | MirType::Set(item) => open.push(item),
                MirType::Dict(key, value) => open.extend([&**key, &**value]),
                MirType::Tuple(items) => open.extend(items),
                MirType::Struct(id) => {
                    let fields = module.struct_def(*id).into_iter().flat_map(|d| &d.fields);
                    open.extend(fields.filter(|field| !field.is_weak).map(|field| &field.ty));
                }
                MirType::Enum(id) => {
                    let cases = module.enum_def(*id).into_iter().flat_map(|d| &d.variants);
                    open.extend(cases.flat_map(|case| &case.fields));
                }
                MirType::Class(id) => {
                    if let Some(class) = module.class_def(*id) {
                        if let Some(drop) = class.drop_fn {
                            self.run(drop);
                        }
                        let strong = class.fields.iter().filter(|field| !field.is_weak);
                        open.extend(strong.map(|field| &field.ty));
                    }
                }
                // These can own any object.
                MirType::Closure { .. }
                | MirType::Existential { .. }
                | MirType::Stream(_)
                | MirType::OpaqueHandle(_) => {
                    for drop in module.classes.iter().filter_map(|class| class.drop_fn) {
                        self.run(drop);
                    }
                }
                MirType::Void
                | MirType::Bool
                | MirType::Int { .. }
                | MirType::Float64
                | MirType::String
                | MirType::FnPtr { .. }
                | MirType::RawPtr => {}
            }
        }
    }
}

/// The closure in an argument, if it is one.
fn closure(
    module: &MirModule,
    func: &MirFunction,
    arg: &Operand,
    value: &dyn Fn(&Place) -> Known,
) -> Option<Known> {
    match module.operand_ty(func, arg)? {
        MirType::Closure { .. } => Some(arg.place().map_or_else(Known::anything, value)),
        MirType::FnPtr { .. } => Some(Known::anything()),
        _ => None,
    }
}

/// The fields of objects on the way to a place.
pub(super) fn fields<'a>(
    module: &'a MirModule,
    func: &'a MirFunction,
    place: &'a Place,
) -> impl Iterator<Item = Field> + 'a {
    place
        .projections
        .iter()
        .enumerate()
        .filter_map(move |(at, step)| {
            let Projection::ClassField(index) = step else {
                return None;
            };
            let object = Place {
                local: place.local,
                projections: place.projections[..at].to_vec(),
            };
            match module.place_ty_ref(func, &object) {
                Some(MirType::Class(id)) => Some((*id, *index)),
                _ => None,
            }
        })
}
