//! Which functions come back to their caller, however their task is cancelled.
//!
//! In `mutex.withLock { page in (page.adding(x), ()) }` the mutex can only give
//! up its value if `adding` returns a new one. A cancellation from outside can
//! be held back, but not while the function waits, since the wait may never
//! end. Lowering asks with [`MirConst::Returns`]. This pass finds the answer
//! for the finished module and removes the way that is not taken.

use std::collections::BTreeSet;

use finch_abi::symbols;

use crate::ir::{
    BlockId, FuncId, MirCallee, MirConst, MirFunction, MirModule, MirType, Operand, TerminatorKind,
};

pub(super) fn run(module: &mut MirModule) {
    if !module.functions.iter().any(asks) {
        return;
    }
    let mut callers = vec![Vec::new(); module.functions.len()];
    let mut may_stay = vec![false; module.functions.len()];
    for func in &module.functions {
        may_stay[func.id.index()] = stays(module, func);
        for callee in called(module, func) {
            callers[callee.index()].push(func.id);
        }
    }
    let mut pending: Vec<_> = module.functions.iter().map(|func| func.id).collect();
    pending.retain(|id| may_stay[id.index()]);
    while let Some(id) = pending.pop() {
        for &caller in &callers[id.index()] {
            if !std::mem::replace(&mut may_stay[caller.index()], true) {
                pending.push(caller);
            }
        }
    }
    for func in &mut module.functions {
        for term in func.blocks.iter_mut().flat_map(|b| &mut b.terminator) {
            if let Some((asked, yes, no)) = question(&term.kind) {
                term.kind = TerminatorKind::Goto(if may_stay[asked.index()] { no } else { yes });
            }
        }
    }
}

fn asks(func: &MirFunction) -> bool {
    let mut terms = func.blocks.iter().flat_map(|block| &block.terminator);
    terms.any(|term| question(&term.kind).is_some())
}

/// The function in question and where to go on if it returns or not.
fn question(term: &TerminatorKind) -> Option<(FuncId, BlockId, BlockId)> {
    match term {
        TerminatorKind::SwitchInt {
            discr: Operand::Const(MirConst::Returns(func)),
            targets,
            otherwise,
        } => Some((*func, targets.first()?.1, *otherwise)),
        _ => None,
    }
}

fn called(module: &MirModule, func: &MirFunction) -> BTreeSet<FuncId> {
    let calls = func.blocks.iter().flat_map(|block| &block.terminator);
    calls
        .filter_map(|term| match &term.kind {
            TerminatorKind::Call { callee, .. } => match callee {
                MirCallee::Direct(id) => Some(*id),
                MirCallee::Witness { table, slot } => {
                    module.witness_table(*table)?.methods.get(*slot).copied()
                }
                _ => None,
            },
            _ => None,
        })
        .collect()
}

/// Whether the function itself can wait, leave with an error of the runtime or
/// call something unknown. The `==` or `hash` of a key always comes back.
fn stays(module: &MirModule, func: &MirFunction) -> bool {
    func.actor_guard.is_some()
        || !func.exit_actions.is_empty()
        || func.blocks.iter().any(
            |block| match block.terminator.as_ref().map(|term| &term.kind) {
                Some(TerminatorKind::PropagateError { .. }) => true,
                Some(TerminatorKind::Call {
                    callee, args, err, ..
                }) => err.is_some() || unknown(module, func, callee, args),
                _ => false,
            },
        )
}

fn unknown(module: &MirModule, func: &MirFunction, callee: &MirCallee, args: &[Operand]) -> bool {
    match callee {
        MirCallee::Direct(_) | MirCallee::Witness { .. } => false,
        MirCallee::Runtime(_) | MirCallee::Builtin(_) => {
            // The check in a loop finds no cancellation while they are held
            // back. A loop ends its own scope, which waits for children only,
            // and starting one counts as a wait.
            let harmless = [symbols::RT_POLL_CHECK, symbols::RT_SCOPE_DRAIN];
            let waits = callee.may_block_or_suspend()
                && !callee
                    .runtime_name()
                    .is_some_and(|name| harmless.contains(&name));
            // The runtime can call any closure that it gets.
            waits
                || args.iter().any(|arg| {
                    matches!(arg, Operand::Const(MirConst::FnPtr(_)))
                        || matches!(
                            module.operand_ty(func, arg),
                            Some(MirType::Closure { .. } | MirType::FnPtr { .. })
                        )
                })
        }
        MirCallee::DynamicWitness { .. }
        | MirCallee::Foreign(_)
        | MirCallee::Closure(_)
        | MirCallee::FnPtr(_) => true,
    }
}
