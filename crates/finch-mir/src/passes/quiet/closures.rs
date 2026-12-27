//! Which closure a local of a function holds.

use std::collections::BTreeSet;

use crate::ir::{
    ClassKind, FuncId, MirFunction, MirModule, MirType, Operand, Place, Projection, Rvalue,
    StatementKind, TerminatorKind,
};

/// Every closure that a value can be.
#[derive(Default, Clone, PartialEq, Eq)]
pub(super) struct Origin {
    /// The function gets it from its caller. Parameters are counted first and
    /// then what a closure captured.
    pub inputs: BTreeSet<usize>,
    /// The function makes it, with one of these bodies.
    pub bodies: BTreeSet<FuncId>,
    /// It comes from a field, a collection or another call.
    pub is_unknown: bool,
}

impl Origin {
    fn unknown() -> Self {
        Self {
            is_unknown: true,
            ..Self::default()
        }
    }

    fn input(index: usize) -> Self {
        Self {
            inputs: BTreeSet::from([index]),
            ..Self::default()
        }
    }

    fn join(&mut self, other: &Self) -> bool {
        let before = (self.inputs.len(), self.bodies.len(), self.is_unknown);
        self.inputs.extend(&other.inputs);
        self.bodies.extend(&other.bodies);
        self.is_unknown |= other.is_unknown;
        before != (self.inputs.len(), self.bodies.len(), self.is_unknown)
    }
}

pub(super) struct Closures<'a> {
    module: &'a MirModule,
    func: &'a MirFunction,
    /// By local. Only those with the type of a closure have an entry that
    /// means something.
    origins: Vec<Origin>,
}

impl<'a> Closures<'a> {
    pub(super) fn of(module: &'a MirModule, func: &'a MirFunction) -> Self {
        let mut all = Self {
            module,
            func,
            origins: vec![Origin::default(); func.locals.len()],
        };
        if !func.locals.iter().any(|decl| decl.ty.is_closure()) {
            return all;
        }
        for (index, param) in func.params.iter().enumerate() {
            all.origins[param.index()] = Origin::input(index);
        }
        // A variable can get its value from one that is assigned later.
        while all.pass() {}
        all
    }

    fn pass(&mut self) -> bool {
        let mut changed = false;
        for block in &self.func.blocks {
            for stmt in &block.statements {
                if let StatementKind::Assign { dest, value } = &stmt.kind
                    && let Some(dest) = dest.whole()
                    && self.func.locals[dest.index()].ty.is_closure()
                {
                    let origin = self.value(value);
                    changed |= self.origins[dest.index()].join(&origin);
                }
            }
            if let Some(term) = &block.terminator
                && let TerminatorKind::Call {
                    dest: Some(dest), ..
                } = &term.kind
                && let Some(dest) = dest.whole()
            {
                changed |= self.origins[dest.index()].join(&Origin::unknown());
            }
        }
        changed
    }

    fn value(&self, value: &Rvalue) -> Origin {
        match value {
            Rvalue::AllocClosure { func, .. } => Origin {
                bodies: BTreeSet::from([*func]),
                ..Origin::default()
            },
            Rvalue::Use(Operand::Copy(place) | Operand::Move(place)) | Rvalue::Take(place) => {
                self.place(place)
            }
            _ => Origin::unknown(),
        }
    }

    /// The closure in `place`, which has the type of one.
    pub(super) fn place(&self, place: &Place) -> Origin {
        match place.projections.as_slice() {
            [] => self.origins[place.local.index()].clone(),
            // What a closure captured by value stays the same.
            [Projection::ClassField(index)] if self.is_environment(place) => {
                Origin::input(self.func.params.len() + index)
            }
            _ => Origin::unknown(),
        }
    }

    /// The closure in an argument. Any other argument has none that could be
    /// called without reading it from a field first.
    pub(super) fn operand(&self, operand: &Operand) -> Option<Origin> {
        match self.module.operand_ty(self.func, operand)? {
            MirType::Closure { .. } => Some(
                operand
                    .place()
                    .map_or_else(Origin::unknown, |at| self.place(at)),
            ),
            MirType::FnPtr { .. } => Some(Origin::unknown()),
            _ => None,
        }
    }

    fn is_environment(&self, place: &Place) -> bool {
        let root = Place::local(place.local);
        self.func.params.first() == Some(&place.local)
            && match self.module.place_ty_ref(self.func, &root) {
                Some(MirType::Class(id)) => {
                    let class = self.module.class_def(*id);
                    class.is_some_and(|class| class.kind == ClassKind::ClosureEnv)
                }
                _ => false,
            }
    }
}
