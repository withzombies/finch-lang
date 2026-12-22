//! The types for which a module needs `ElemOps`, `DictOps` or `SetOps`.

use std::collections::HashSet;

use finch_abi::symbols;
use finch_mir::{
    AggregateKind, ClosureAbi, MirCallee, MirFunction, MirModule, MirType, Operand, Place, Rvalue,
    StatementKind, TerminatorKind,
};

use crate::lower::term::{Arg, plan};

/// Types in the order of their first use, which numbers their symbols.
pub(super) struct Unique<T> {
    pub(super) order: Vec<T>,
    seen: HashSet<T>,
}

impl<T> Default for Unique<T> {
    fn default() -> Self {
        Self {
            order: Vec::new(),
            seen: HashSet::new(),
        }
    }
}

impl<T: Clone + Eq + std::hash::Hash> Unique<T> {
    pub(super) fn add(&mut self, value: &T) {
        if !self.seen.contains(value) {
            self.seen.insert(value.clone());
            self.order.push(value.clone());
        }
    }
}

#[derive(Default)]
pub(super) struct Collections {
    pub(super) elements: Unique<MirType>,
    pub(super) entries: Unique<(MirType, MirType)>,
    pub(super) members: Unique<MirType>,
    visited: HashSet<MirType>,
}

impl Collections {
    pub(super) fn of(module: &MirModule) -> Self {
        let mut found = Self::default();
        let fields = module.structs.iter().flat_map(|def| &def.fields);
        let fields = fields.chain(module.classes.iter().flat_map(|def| &def.fields));
        for field in fields {
            found.visit(&field.ty);
        }
        for case in module.enums.iter().flat_map(|def| &def.variants) {
            for ty in &case.fields {
                found.visit(ty);
            }
        }
        for function in &module.functions {
            found.visit(&function.return_ty);
            for local in &function.locals {
                found.visit(&local.ty);
            }
            for block in &function.blocks {
                for statement in &block.statements {
                    if let StatementKind::Assign { value, .. } = &statement.kind
                        && let Rvalue::Aggregate { kind, .. } = value
                        && let AggregateKind::Array(element) = kind
                    {
                        found.elements.add(element);
                    }
                }
                if let Some(terminator) = &block.terminator
                    && let TerminatorKind::Call {
                        callee: MirCallee::Runtime(name),
                        args,
                        dest,
                        ..
                    } = &terminator.kind
                {
                    found.call(module, function, name, args, dest.as_ref());
                }
            }
        }
        found
    }

    /// Finds every collection inside a type.
    fn visit(&mut self, ty: &MirType) {
        let nested = !matches!(
            ty,
            MirType::Array(_)
                | MirType::Stream(_)
                | MirType::Set(_)
                | MirType::Dict(..)
                | MirType::Tuple(_)
                | MirType::Closure { .. }
                | MirType::FnPtr { .. }
        );
        if nested || self.visited.contains(ty) {
            return;
        }
        self.visited.insert(ty.clone());
        match ty {
            MirType::Array(element) | MirType::Stream(element) => {
                self.elements.add(element);
                self.visit(element);
            }
            MirType::Set(member) => {
                self.members.add(member);
                self.visit(member);
            }
            MirType::Dict(key, value) => {
                self.entries.add(&((**key).clone(), (**value).clone()));
                self.visit(key);
                self.visit(value);
            }
            MirType::Tuple(items) => items.iter().for_each(|item| self.visit(item)),
            MirType::Closure {
                params,
                ret,
                abi,
                is_send: false,
            } => {
                if let ClosureAbi::Outcome(Some(error)) = abi {
                    self.visit(error);
                }
                params.iter().for_each(|param| self.visit(param));
                self.visit(ret);
            }
            MirType::FnPtr { params, ret } => {
                params.iter().for_each(|param| self.visit(param));
                self.visit(ret);
            }
            _ => {}
        }
    }

    /// Adds the types for which a runtime call passes a table.
    fn call(
        &mut self,
        module: &MirModule,
        function: &MirFunction,
        name: &str,
        args: &[Operand],
        dest: Option<&Place>,
    ) {
        let arg = |index: usize| module.operand_ty(function, args.get(index)?);
        if matches!(name, symbols::RT_SERVICE_SERVE | symbols::RT_SERVICE_CALL) {
            // Every reply crosses a typed slot. A factory also
            // moves the active result field into its own slot.
            if let Some(MirType::Closure { ret, .. }) = arg(args.len().saturating_sub(1)) {
                self.elements.add(&ret);
                if name == symbols::RT_SERVICE_SERVE
                    && let MirType::Enum(id) = *ret
                    && let Some(result) = module.enum_def(id)
                {
                    for field in result.variants.iter().flat_map(|case| &case.fields) {
                        self.elements.add(field);
                    }
                }
            }
            return;
        }
        let Some((slots, _)) = plan(name, args.len()) else {
            return;
        };
        let result = dest.and_then(|dest| module.place_ty(function, dest));
        for slot in slots {
            let (of, types) = match slot {
                Arg::Elems(of) => (of, &mut self.elements),
                Arg::Members(of) => (of, &mut self.members),
                // A dictionary is always the type of a local.
                _ => continue,
            };
            if let Some(ty) = of.ty(arg, result.as_ref()) {
                types.add(&ty);
            }
        }
    }
}
