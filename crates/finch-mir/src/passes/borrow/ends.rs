//! Where a function would end a parameter that it owns, and what follows.
//!
//! The caller releases a lent argument when the call returns. An owned one
//! ends after its last use. If something in between can take time or memory,
//! a lent value would stay for all of it, for example while a task waits.

use std::collections::BTreeSet;

use crate::ir::{
    BasicBlock, LocalId, MirCallee, MirFunction, Operand, Place, Rvalue, StatementKind,
    TerminatorKind,
};
#[cfg(test)]
use crate::passes::last_use::compute_live_out;
use crate::passes::last_use::{transfer_statement, transfer_terminator};

/// Precomputed reachability showing which locals end before work in a function.
pub(super) struct Ends {
    ended: Vec<bool>,
}

impl Ends {
    #[cfg(test)]
    pub(super) fn of(func: &MirFunction) -> Self {
        let live_out = compute_live_out(func);
        Self::with_live_out(func, &live_out)
    }

    /// Computes in a single linear pass over `func` and a single backward BFS
    /// which locals (and therefore which candidate parameters) can end before
    /// a call, allocation, or loop.
    pub(super) fn with_live_out(func: &MirFunction, live_out: &[BTreeSet<LocalId>]) -> Self {
        let n_locals = func.locals.len();
        let mut ended = vec![false; n_locals];
        let mut rev_transfers: Vec<Vec<LocalId>> = vec![Vec::new(); n_locals];
        let work_after = func.work_after();

        for ((block, live_ref), &work) in func.blocks.iter().zip(live_out).zip(&work_after) {
            scan_block(
                block,
                live_ref.clone(),
                work,
                &mut ended,
                &mut rev_transfers,
            );
        }

        let mut queue: Vec<usize> = (0..n_locals).filter(|&i| ended[i]).collect();
        while let Some(to_idx) = queue.pop() {
            for &from in &rev_transfers[to_idx] {
                let from_idx = from.index();
                if let Some(slot) = ended.get_mut(from_idx)
                    && !*slot
                {
                    *slot = true;
                    queue.push(from_idx);
                }
            }
        }

        Self { ended }
    }

    /// Would the function end this parameter before a call, an allocation or
    /// a loop? Follow it into the variables that take it over.
    pub(super) fn before_work(&self, param: LocalId) -> bool {
        self.ended.get(param.index()).copied().unwrap_or(false)
    }
}

/// Go through a block from its end once, recording locals that die while work
/// follows and last-use assignment edges `from -> to` (`rev_transfers[to].push(from)`).
fn scan_block(
    block: &BasicBlock,
    mut live: BTreeSet<LocalId>,
    mut work: bool,
    ended: &mut [bool],
    rev_transfers: &mut [Vec<LocalId>],
) {
    if let Some(term) = &block.terminator {
        if let TerminatorKind::Call { callee, args, .. } = &term.kind
            && work
        {
            for (index, arg) in args.iter().enumerate() {
                let by_name = matches!(callee, MirCallee::Direct(_));
                let receiver = index == 0 && matches!(callee, MirCallee::Witness { .. });
                if (by_name || receiver)
                    && let Some(local) = arg.place().and_then(Place::whole)
                    && !live.contains(&local)
                    && let Some(slot) = ended.get_mut(local.index())
                {
                    *slot = true;
                }
            }
        }
        work |= term.kind.does_work();
        transfer_terminator(&term.kind, &mut live);
    }
    for stmt in block.statements.iter().rev() {
        match &stmt.kind {
            StatementKind::StorageDead(local) if work => {
                if let Some(slot) = ended.get_mut(local.index()) {
                    *slot = true;
                }
            }
            StatementKind::Assign {
                dest,
                value: Rvalue::Use(Operand::Copy(from) | Operand::Move(from)),
            } => {
                if let (Some(to), Some(from)) = (dest.whole(), from.whole())
                    && to != LocalId::RETURN_PLACE
                    && !live.contains(&from)
                    && let Some(preds) = rev_transfers.get_mut(to.index())
                {
                    preds.push(from);
                }
            }
            _ => {}
        }
        work |= stmt.kind.does_work();
        transfer_statement(&stmt.kind, &mut live);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::{BlockId, FuncId, MirType};
    use finch_diagnostics::Span;

    /// `fn(text) { callee(text); [while n == 0 {}]; return }`. The lowered
    /// loops all call the scheduler. This one does not.
    fn hands_on(waits: bool) -> MirFunction {
        let (span, id) = (Span::DUMMY, FuncId::new(0));
        let params = vec![(None, MirType::String, span), (None, MirType::i64(), span)];
        let mut func = MirFunction::new(id, "hands_on", params, MirType::Void, span);
        let (text, n) = (func.params[0], func.params[1]);
        let header = func.add_block();
        let done = func.add_block();
        let call = TerminatorKind::Call {
            callee: MirCallee::Direct(FuncId::new(1)),
            args: vec![Operand::copy_local(text)],
            dest: None,
            ok: header,
            err: None,
            cancel: None,
            commits_grant: false,
            handoff: None,
        };
        func.terminate(BlockId::ENTRY, call, span);
        let next = if waits { header } else { done };
        let turn = TerminatorKind::SwitchInt {
            discr: Operand::copy_local(n),
            targets: vec![(0, next)],
            otherwise: done,
        };
        func.terminate(header, turn, span);
        func.terminate(done, TerminatorKind::Return, span);
        func
    }

    #[test]
    fn a_loop_is_work_even_if_it_calls_nothing() {
        for waits in [true, false] {
            let func = hands_on(waits);
            assert_eq!(Ends::of(&func).before_work(func.params[0]), waits);
        }
    }
}
