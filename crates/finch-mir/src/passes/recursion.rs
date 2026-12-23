//! Give each function that can call itself a way to stop at its start.
//!
//! Such a function always checks the stack before it starts. A cancellation
//! makes that check fail, and the slow path then has to report the
//! cancellation instead of running the body. The callee owns its arguments, so
//! something has to release them. This pass adds a second function for that:
//! it has the same parameters and only leaves with `PropagateCancel`.
//! [`super::arc_elaborate`] adds the releases, as it does for any function.
//!
//! The rule is that a function can stop at its start if a chain of calls leads
//! from it back to itself. An indirect call counts as a call to every function
//! of the module that has the type of the closure or implements the trait
//! requirement. Creating a closure counts as a call too, because the runtime
//! may run it. This can include a function that never recurses. It then has one more
//! place where a cancellation can end it, but no slower start.

use std::collections::HashMap;
use std::hash::Hash;

use finch_sema::graph::Dependencies;

use crate::ir::{
    BlockId, FuncId, LocalId, MirCallee, MirConst, MirFunction, MirModule, MirType, Operand,
    Rvalue, StatementKind, Terminator, TerminatorKind,
};

/// The possible targets of an indirect call.
#[derive(PartialEq, Eq, Hash)]
enum Target {
    Signature(Vec<MirType>, MirType),
    Requirement(u32),
}

/// Functions come first, by index. Every [`Target`] follows as one more node.
struct Calls {
    edges: Vec<Vec<usize>>,
    targets: HashMap<Target, usize>,
}

impl Calls {
    fn target(&mut self, target: Target) -> usize {
        let next = self.edges.len();
        let node = *self.targets.entry(target).or_insert(next);
        if node == next {
            self.edges.push(Vec::new());
        }
        node
    }

    fn signature(&mut self, ty: Option<&MirType>) -> Option<usize> {
        match ty? {
            MirType::Closure { params, ret, .. } | MirType::FnPtr { params, ret } => {
                Some(self.target(Target::Signature(params.clone(), (**ret).clone())))
            }
            _ => None,
        }
    }

    fn of(module: &MirModule) -> Self {
        let mut calls = Self {
            edges: vec![Vec::new(); module.functions.len()],
            targets: HashMap::new(),
        };
        for table in &module.witness_tables {
            let requirements = table
                .traits
                .iter()
                .filter_map(|id| module.witness_signatures.get(id))
                .flatten();
            for (method, signature) in table.methods.iter().zip(requirements) {
                let node = calls.target(Target::Requirement(signature.requirement));
                calls.edges[node].push(method.index());
            }
        }
        for (index, func) in module.functions.iter().enumerate() {
            calls.visit(module, func, index);
        }
        calls
    }

    fn visit(&mut self, module: &MirModule, func: &MirFunction, from: usize) {
        for block in &func.blocks {
            for statement in &block.statements {
                if let StatementKind::Assign { dest, value } = &statement.kind
                    && let Rvalue::AllocClosure { func: body, .. } = value
                {
                    self.edges[from].push(body.index());
                    if let Some(node) = self.signature(module.place_ty_ref(func, dest)) {
                        self.edges[node].push(body.index());
                    }
                }
            }
            let Some(TerminatorKind::Call { callee, args, .. }) =
                block.terminator.as_ref().map(|t| &t.kind)
            else {
                continue;
            };
            let next = match callee {
                MirCallee::Direct(id) => Some(id.index()),
                MirCallee::Witness { table, slot } => module
                    .witness_tables
                    .get(table.index())
                    .and_then(|table| table.methods.get(*slot))
                    .map(|id| id.index()),
                MirCallee::DynamicWitness { requirement, .. } => {
                    Some(self.target(Target::Requirement(*requirement)))
                }
                MirCallee::Closure(place) | MirCallee::FnPtr(place) => {
                    self.signature(module.place_ty_ref(func, place))
                }
                // The runtime can run any closure that it receives.
                MirCallee::Runtime(_) | MirCallee::Builtin(_) | MirCallee::Foreign(_) => {
                    for arg in args {
                        let node = match arg {
                            Operand::Const(MirConst::FnPtr(id)) => Some(id.index()),
                            Operand::Const(_) => None,
                            Operand::Copy(place) | Operand::Move(place) => {
                                self.signature(module.place_ty_ref(func, place))
                            }
                        };
                        self.edges[from].extend(node);
                    }
                    None
                }
            };
            self.edges[from].extend(next);
        }
    }
}

/// Add the second function of every function that can call itself. Run this
/// after self-calls in tail position have become loops, which stop on their
/// own, and before ownership elaboration.
pub fn run_recursion_stops(module: &mut MirModule) -> usize {
    let calls = Calls::of(module);
    let graph = Dependencies::build(0..calls.edges.len(), |node| calls.edges[node].clone());
    let functions = module.functions.len();
    let recursive = graph.cycles.into_iter().flatten();
    let mut recursive: Vec<_> = recursive.filter(|&node| node < functions).collect();
    recursive.sort_unstable();
    let mut added = 0;
    for index in recursive {
        let func = &module.functions[index];
        // A cleanup runs to its end, and the process entry has no caller.
        if !func.is_cancellable || func.is_exit_action || module.entry_fn == Some(func.id) {
            continue;
        }
        let stop = stop_function(func);
        let id = module.add_function(stop);
        module.functions[index].stop = Some(id);
        added += 1;
    }
    added
}

fn stop_function(func: &MirFunction) -> MirFunction {
    let params = func
        .params
        .iter()
        .map(|&param| {
            let local = &func.locals[param.index()];
            (local.name.clone(), local.ty.clone(), local.span)
        })
        .collect();
    let mut stop = MirFunction::new(
        FuncId::new(0),
        format!("{}$stop", func.symbol),
        params,
        func.return_ty.clone(),
        func.span,
    );
    stop.borrowed_params = func
        .borrowed_params
        .iter()
        .filter_map(|borrowed| func.params.iter().position(|param| param == borrowed))
        .map(|position| LocalId::new(position as u32 + 1))
        .collect();
    stop.error_ty.clone_from(&func.error_ty);
    stop.blocks[BlockId::ENTRY.index()].terminator =
        Some(Terminator::new(TerminatorKind::PropagateCancel, func.span));
    stop
}

#[cfg(test)]
mod tests;
