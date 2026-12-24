//! Where a function would end a parameter that it owns, and what follows.
//!
//! The caller releases a lent argument when the call returns. An owned one
//! ends after its last use. If something in between can take time or memory,
//! a lent value would stay for all of it, for example while a task waits.

use std::collections::BTreeSet;

use crate::ir::{
    AggregateKind, BasicBlock, LocalId, MirCallee, MirConst, MirFunction, Operand, Place, Rvalue,
    Statement, StatementKind, TerminatorKind,
};
use crate::passes::last_use::{compute_live_out, transfer_statement, transfer_terminator};

/// What one function does after each of its blocks.
pub(super) struct Ends<'a> {
    func: &'a MirFunction,
    live_out: Vec<BTreeSet<LocalId>>,
    /// By block: work can follow its last instruction.
    work_after: Vec<bool>,
}

impl<'a> Ends<'a> {
    pub(super) fn of(func: &'a MirFunction) -> Self {
        Self {
            func,
            live_out: compute_live_out(func),
            work_after: work_after(func),
        }
    }

    /// Would the function end this parameter before a call, an allocation or
    /// a loop? Follow it into the variables that take it over.
    pub(super) fn before_work(&self, param: LocalId) -> bool {
        let mut names = BTreeSet::from([param]);
        loop {
            let count = names.len();
            for ((block, live), &work) in self
                .func
                .blocks
                .iter()
                .zip(&self.live_out)
                .zip(&self.work_after)
            {
                if ends_in(block, live.clone(), work, &mut names) {
                    return true;
                }
            }
            if names.len() == count {
                return false;
            }
        }
    }
}

/// Go through a block from its end. `live` and `work` say what follows.
fn ends_in(
    block: &BasicBlock,
    mut live: BTreeSet<LocalId>,
    mut work: bool,
    names: &mut BTreeSet<LocalId>,
) -> bool {
    if let Some(term) = &block.terminator {
        if let TerminatorKind::Call { callee, args, .. } = &term.kind {
            let gives = |(index, arg): (usize, &Operand)| {
                let by_name = matches!(callee, MirCallee::Direct(_));
                let receiver = index == 0 && matches!(callee, MirCallee::Witness { .. });
                let local = arg.place().and_then(Place::whole);
                (by_name || receiver)
                    && local.is_some_and(|local| names.contains(&local) && !live.contains(&local))
            };
            if work && args.iter().enumerate().any(gives) {
                return true;
            }
        }
        work |= terminator_works(&term.kind);
        transfer_terminator(&term.kind, &mut live);
    }
    for stmt in block.statements.iter().rev() {
        match &stmt.kind {
            StatementKind::StorageDead(local) if work && names.contains(local) => return true,
            StatementKind::Assign {
                dest,
                value: Rvalue::Use(Operand::Copy(from) | Operand::Move(from)),
            } => {
                if let (Some(to), Some(from)) = (dest.whole(), from.whole())
                    && to != LocalId::RETURN_PLACE
                    && names.contains(&from)
                    && !live.contains(&from)
                {
                    names.insert(to);
                }
            }
            _ => {}
        }
        work |= statement_works(stmt);
        transfer_statement(&stmt.kind, &mut live);
    }
    false
}

/// Can a call, an allocation or a loop follow each block?
fn work_after(func: &MirFunction) -> Vec<bool> {
    let next: Vec<Vec<usize>> = func
        .blocks
        .iter()
        .map(|block| {
            let term = block.terminator.iter();
            term.flat_map(|term| term.kind.successors())
                .map(|id| id.index())
                .collect()
        })
        .collect();
    let mut works: Vec<bool> = func
        .blocks
        .iter()
        .enumerate()
        .map(|(at, block)| {
            block.statements.iter().any(statement_works)
                || block
                    .terminator
                    .as_ref()
                    .is_some_and(|term| terminator_works(&term.kind))
                || returns_to(at, &next)
        })
        .collect();
    let follows = |works: &[bool], at: usize| {
        next.get(at)
            .is_some_and(|next| next.iter().any(|&b| works.get(b).copied().unwrap_or(true)))
    };
    let mut changed = true;
    while changed {
        changed = false;
        for at in (0..works.len()).rev() {
            if !works[at] && follows(&works, at) {
                works[at] = true;
                changed = true;
            }
        }
    }
    (0..works.len()).map(|at| follows(&works, at)).collect()
}

/// Is this block part of a loop?
fn returns_to(start: usize, next: &[Vec<usize>]) -> bool {
    let mut seen = BTreeSet::new();
    let mut pending = vec![start];
    while let Some(at) = pending.pop() {
        for &to in next.get(at).into_iter().flatten() {
            if to == start {
                return true;
            }
            if seen.insert(to) {
                pending.push(to);
            }
        }
    }
    false
}

fn terminator_works(term: &TerminatorKind) -> bool {
    let mut works = matches!(term, TerminatorKind::Call { .. });
    term.for_each_operand(|op| works |= makes_string(op));
    works
}

fn statement_works(stmt: &Statement) -> bool {
    let mut works = match &stmt.kind {
        StatementKind::Assign { value, .. } => matches!(
            value,
            Rvalue::AllocClass { .. }
                | Rvalue::AllocClosure { .. }
                | Rvalue::BoxExistential { .. }
                | Rvalue::Aggregate {
                    kind: AggregateKind::Array(_),
                    ..
                }
        ),
        _ => false,
    };
    stmt.kind.for_each_operand(|op| works |= makes_string(op));
    works
}

fn makes_string(op: &Operand) -> bool {
    matches!(op, Operand::Const(MirConst::String(text)) if !text.is_empty())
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
