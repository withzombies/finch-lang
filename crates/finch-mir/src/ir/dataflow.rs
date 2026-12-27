//! The queue of a forward analysis over the blocks of one function.
//!
//! A pass and the verifier that checks its result both use this queue. They
//! share nothing else: each caller applies its own instructions to a state and
//! passes its own join, so that a mistake in the transfer or the join of a
//! pass is not repeated by the check of that pass.

use std::collections::VecDeque;

use super::{BlockId, MirFunction};

/// The state at the start of each block, and the blocks still to visit.
///
/// Blocks leave in the order they entered, from the entry block. Each pending
/// block reads the latest merged input when popped, so a second change while
/// it is queued needs no additional visit.
pub(crate) struct Forward<S> {
    entries: Vec<Option<S>>,
    queued: Vec<bool>,
    worklist: VecDeque<BlockId>,
}

impl<S: Clone> Forward<S> {
    /// Start at the entry block with `entry`.
    pub(crate) fn new(func: &MirFunction, entry: S) -> Self {
        let mut flow = Self {
            entries: vec![None; func.blocks.len()],
            queued: vec![false; func.blocks.len()],
            worklist: VecDeque::new(),
        };
        flow.propagate(BlockId::ENTRY, &entry, |_, _| false);
        flow
    }

    /// The next block to visit, with a copy of the state at its start.
    pub(crate) fn pop(&mut self) -> Option<(BlockId, S)> {
        while let Some(block) = self.worklist.pop_front() {
            self.queued[block.index()] = false;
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
        if changed && !self.queued[index] {
            self.queued[index] = true;
            self.worklist.push_back(target);
        }
    }

    /// The state at the start of each block, or nothing for a block that no
    /// path reaches.
    pub(crate) fn into_entries(self) -> Vec<Option<S>> {
        self.entries
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use finch_diagnostics::Span;

    use super::*;
    use crate::ir::{FuncId, MirType};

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
        let mut flow = Forward::new(&function(3), BTreeSet::new());
        assert_eq!(flow.pop(), Some((block(0), BTreeSet::new())));
        flow.propagate(block(2), &BTreeSet::from([1]), union);
        flow.propagate(block(1), &BTreeSet::from([2]), union);
        flow.propagate(block(2), &BTreeSet::from([3]), union);
        assert_eq!(flow.pop(), Some((block(2), BTreeSet::from([1, 3]))));
        assert_eq!(flow.pop(), Some((block(1), BTreeSet::from([2]))));
        assert_eq!(flow.pop(), None);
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
