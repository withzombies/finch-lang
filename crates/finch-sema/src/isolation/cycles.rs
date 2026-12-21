//! Strong storage edges on nominal types and on specialized MIR layouts.

use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::Hash;

use crate::graph::Dependencies;

/// A path to a known cycle does not imply a path back. A closure or
/// existential can hide such a return path to any of its strong owners.
pub struct StorageCycles<N> {
    members: HashSet<N>,
    // First step on a shortest path to a known cycle or erased edge.
    next: HashMap<N, Option<N>>,
}

impl<N: Copy + Ord + Hash> StorageCycles<N> {
    /// Only stored, strong edges belong in the graph. Calls and type
    /// signatures give no information about the contents of an environment.
    pub fn analyze<I: IntoIterator<Item = N>>(
        nodes: &[N],
        edges: impl Fn(N) -> I,
        is_class: impl Fn(N) -> bool,
        erased: impl Fn(N) -> bool,
    ) -> Self {
        let graph = Dependencies::build(nodes.iter().copied(), edges);
        let mut members: HashSet<_> = graph
            .cycles
            .iter()
            .filter(|group| group.iter().copied().any(&is_class))
            .flatten()
            .copied()
            .collect();

        // Track erased paths separately. A type may have a short path
        // into a known ring and a longer path to a callback that captures it.
        let mut hidden = HashSet::new();
        let mut next = HashMap::new();
        let mut pending = VecDeque::new();
        for &id in nodes {
            if erased(id) {
                hidden.insert(id);
            }
            if hidden.contains(&id) || members.contains(&id) {
                next.insert(id, None);
                pending.push_back(id);
            }
        }
        while let Some(child) = pending.pop_front() {
            for &parent in graph.users(child) {
                let mut changed = false;
                if let std::collections::hash_map::Entry::Vacant(entry) = next.entry(parent) {
                    entry.insert(Some(child));
                    changed = true;
                }
                if hidden.contains(&child) && hidden.insert(parent) {
                    changed = true;
                }
                if changed {
                    pending.push_back(parent);
                }
            }
        }
        members.extend(hidden);
        Self { members, next }
    }

    /// A nonfinal local release may leave only internal references.
    pub fn can_cycle(&self, id: N) -> bool {
        self.members.contains(&id)
    }

    /// A handoff may need to flush candidates in the reachable graph.
    pub fn reaches_cycle(&self, id: N) -> bool {
        self.next.contains_key(&id)
    }

    pub(super) fn next(&self, id: N) -> Option<N> {
        self.next.get(&id).copied().flatten()
    }
}
