//! The queue of a forward analysis over the blocks of one function.
//!
//! A pass and the verifier that checks its result both use this queue. They
//! share nothing else: each caller applies its own instructions to a state and
//! passes its own join, so that a mistake in the transfer or the join of a
//! pass is not repeated by the check of that pass.

use std::collections::BTreeSet;

use super::{BlockId, MirFunction};

/// The state at the start of each block, and the blocks still to visit.
///
/// The pending block that is first in reverse postorder leaves first. So a
/// block waits for all the blocks before it, except in a loop. Each pending
/// block reads the latest merged input when popped, so a second change while
/// it is queued needs no additional visit.
pub(crate) struct Forward<S> {
    entries: Vec<Option<S>>,
    /// The place of each block in reverse postorder, and the block there.
    ranks: Vec<usize>,
    order: Vec<BlockId>,
    /// The ranks of the blocks still to visit.
    pending: BTreeSet<usize>,
}

impl<S: Clone> Forward<S> {
    /// Start at the entry block with `entry`.
    pub(crate) fn new(func: &MirFunction, entry: S) -> Self {
        let order = reverse_postorder(func);
        let mut ranks = vec![0; func.blocks.len()];
        for (rank, block) in order.iter().enumerate() {
            ranks[block.index()] = rank;
        }
        let mut flow = Self {
            entries: vec![None; func.blocks.len()],
            ranks,
            order,
            pending: BTreeSet::new(),
        };
        flow.propagate(BlockId::ENTRY, &entry, |_, _| false);
        flow
    }

    /// The next block to visit, with a copy of the state at its start.
    pub(crate) fn pop(&mut self) -> Option<(BlockId, S)> {
        while let Some(rank) = self.pending.pop_first() {
            let block = self.order[rank];
            if let Some(state) = &self.entries[block.index()] {
                return Some((block, state.clone()));
            }
        }
        None
    }

    /// Bring `state` to the start of `target`. The first state is stored.
    /// Later ones go through `join`, which says whether the stored state
    /// changed. A block that changed is visited again.
    pub(crate) fn propagate(
        &mut self,
        target: BlockId,
        state: &S,
        mut join: impl FnMut(&mut S, &S) -> bool,
    ) {
        let index = target.index();
        let changed = match self.entries.get_mut(index) {
            None => return,
            Some(slot @ None) => {
                *slot = Some(state.clone());
                true
            }
            Some(Some(entry)) => join(entry, state),
        };
        if changed {
            self.pending.insert(self.ranks[index]);
        }
    }

    /// The state at the start of each block, or nothing for a block that no
    /// path reaches.
    pub(crate) fn into_entries(self) -> Vec<Option<S>> {
        self.entries
    }
}

/// Every block, those that no path reaches at the end.
fn reverse_postorder(func: &MirFunction) -> Vec<BlockId> {
    let mut seen = vec![false; func.blocks.len()];
    let mut order = Vec::with_capacity(func.blocks.len());
    let mut stack = vec![(BlockId::ENTRY, false)];
    while let Some((block, returning)) = stack.pop() {
        if returning {
            order.push(block);
        } else if seen.get(block.index()) == Some(&false) {
            seen[block.index()] = true;
            stack.push((block, true));
            let end = func.blocks[block.index()].terminator.as_ref();
            let next = end.map(|end| end.kind.successors()).unwrap_or_default();
            stack.extend(next.into_iter().map(|next| (next, false)));
        }
    }
    order.reverse();
    let rest = (0..seen.len()).filter(|&index| !seen[index]);
    order.extend(rest.map(|index| BlockId::new(index as u32)));
    order
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use finch_diagnostics::Span;

    use super::*;
    use crate::ir::{FuncId, LocalId, MirType, Operand, Place, TerminatorKind};

    fn function(blocks: usize) -> MirFunction {
        let mut func =
            MirFunction::new(FuncId::new(0), "f", Vec::new(), MirType::Void, Span::DUMMY);
        while func.blocks.len() < blocks {
            func.add_block();
        }
        func
    }

    fn union(entry: &mut BTreeSet<u8>, incoming: &BTreeSet<u8>) -> bool {
        let before = entry.len();
        entry.extend(incoming);
        entry.len() != before
    }

    fn block(index: u32) -> BlockId {
        BlockId::new(index)
    }

    #[test]
    fn the_first_state_of_a_block_is_stored_without_a_join() {
        let mut flow = Forward::new(&function(3), BTreeSet::from([1]));
        assert_eq!(flow.pop(), Some((block(0), BTreeSet::from([1]))));
        let mut joins = 0;
        flow.propagate(block(2), &BTreeSet::from([2]), |_, _| {
            joins += 1;
            true
        });
        assert_eq!(joins, 0);
        assert_eq!(flow.pop(), Some((block(2), BTreeSet::from([2]))));
        assert_eq!(flow.pop(), None);
        let entries = flow.into_entries();
        assert_eq!(
            entries,
            [Some(BTreeSet::from([1])), None, Some(BTreeSet::from([2]))]
        );
    }

    #[test]
    fn a_join_that_changes_the_state_visits_the_block_again() {
        let mut flow = Forward::new(&function(2), BTreeSet::new());
        assert_eq!(flow.pop(), Some((block(0), BTreeSet::new())));
        flow.propagate(block(1), &BTreeSet::from([1]), union);
        assert_eq!(flow.pop(), Some((block(1), BTreeSet::from([1]))));
        // The back edge of a loop brings the same state: nothing to do.
        flow.propagate(block(1), &BTreeSet::from([1]), union);
        assert_eq!(flow.pop(), None);
        flow.propagate(block(1), &BTreeSet::from([2]), union);
        assert_eq!(flow.pop(), Some((block(1), BTreeSet::from([1, 2]))));
        assert_eq!(flow.pop(), None);
    }

    #[test]
    fn a_queued_block_is_not_queued_twice_and_blocks_leave_in_order() {
        // 0 -> 2 -> 1
        let mut func = function(3);
        func.terminate(block(0), TerminatorKind::Goto(block(2)), Span::DUMMY);
        func.terminate(block(2), TerminatorKind::Goto(block(1)), Span::DUMMY);
        let mut flow = Forward::new(&func, BTreeSet::new());
        assert_eq!(flow.pop(), Some((block(0), BTreeSet::new())));
        flow.propagate(block(1), &BTreeSet::from([2]), union);
        flow.propagate(block(2), &BTreeSet::from([1]), union);
        flow.propagate(block(2), &BTreeSet::from([3]), union);
        assert_eq!(flow.pop(), Some((block(2), BTreeSet::from([1, 3]))));
        assert_eq!(flow.pop(), Some((block(1), BTreeSet::from([2]))));
        assert_eq!(flow.pop(), None);
    }

    /// Each branch has a short side and a long one, and each block adds a fact.
    /// In the order of arrival, the short sides run ahead, and each later
    /// branch is visited again for every fact that comes after them.
    #[test]
    fn a_function_without_a_loop_visits_each_block_once() {
        let branches = 20;
        let mut func = function(3 * branches + 1);
        for at in (0..3 * branches as u32).step_by(3) {
            let ends = [
                TerminatorKind::SwitchInt {
                    discr: Operand::Copy(Place::local(LocalId::new(0))),
                    targets: vec![(0, block(at + 3))],
                    otherwise: block(at + 1),
                },
                TerminatorKind::Goto(block(at + 2)),
                TerminatorKind::Goto(block(at + 3)),
            ];
            for (own, end) in (at..).zip(ends) {
                func.terminate(block(own), end, Span::DUMMY);
            }
        }
        let mut visits = Vec::new();
        let mut flow = Forward::new(&func, BTreeSet::new());
        while let Some((at, mut state)) = flow.pop() {
            visits.push(at.index());
            state.insert(at.index() as u8);
            let end = func.blocks[at.index()].terminator.as_ref();
            for next in end.map(|end| end.kind.successors()).unwrap_or_default() {
                flow.propagate(next, &state, union);
            }
        }
        assert_eq!(visits, (0..func.blocks.len()).collect::<Vec<_>>());
    }

    #[test]
    fn a_function_without_blocks_has_nothing_to_visit() {
        let mut func = function(0);
        func.blocks.clear();
        let mut flow = Forward::new(&func, 0_u8);
        assert_eq!(flow.pop(), None);
        assert!(flow.into_entries().is_empty());
    }
}
