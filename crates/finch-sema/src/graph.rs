//! Dependencies between Finch definitions. Alias expansion uses finish order.
//! Cleanup and isolation use cycles and reverse edges to propagate facts.

use std::collections::{HashMap, HashSet};
use std::hash::Hash;

use crate::ids::DefId;

pub(crate) struct Dependencies<N = DefId> {
    users: HashMap<N, Vec<N>>,
    /// Strongly connected components with a cycle, including self-edges.
    pub(crate) cycles: Vec<Vec<N>>,
}

impl<N: Copy + Ord + Hash> Dependencies<N> {
    /// Kosaraju's two walks use explicit stacks so source-level nesting does
    /// not determine the depth of the compiler's native stack. A dependency
    /// outside the package (e.g. a prelude function) can be a leaf.
    pub(crate) fn build<I: IntoIterator<Item = N>>(
        roots: impl IntoIterator<Item = N>,
        dependencies: impl Fn(N) -> I,
    ) -> Self {
        Self::in_order(roots, dependencies).0
    }

    /// The second result is a postorder, with dependencies before users
    /// except for edges inside one cycle.
    pub(crate) fn in_order<I: IntoIterator<Item = N>>(
        roots: impl IntoIterator<Item = N>,
        dependencies: impl Fn(N) -> I,
    ) -> (Self, Vec<N>) {
        // Record finish order while transposing the graph.
        let mut users: HashMap<N, Vec<N>> = HashMap::new();
        let mut visited = HashSet::new();
        let mut finished = Vec::new();
        let mut stack = Vec::new();
        for root in roots {
            stack.push((root, false));
            while let Some((node, returning)) = stack.pop() {
                if returning {
                    finished.push(node);
                } else if visited.insert(node) {
                    stack.push((node, true));
                    for dep in dependencies(node) {
                        users.entry(dep).or_default().push(node);
                        stack.push((dep, false));
                    }
                }
            }
        }
        // Keep diagnostic choices stable even when callers provided hash sets.
        for parents in users.values_mut() {
            parents.sort_unstable();
            parents.dedup();
        }

        // In reverse finish order, the remaining predecessors of a vertex
        // are exactly the other members of its component.
        let mut pending = Vec::new();
        let mut component = Vec::new();
        let mut cycles = Vec::new();
        for &root in finished.iter().rev() {
            if !visited.remove(&root) {
                continue;
            }
            pending.push(root);
            while let Some(node) = pending.pop() {
                component.push(node);
                if let Some(parents) = users.get(&node) {
                    pending.extend(parents.iter().copied().filter(|p| visited.remove(p)));
                }
            }
            if component.len() > 1 || users.get(&root).is_some_and(|ps| ps.contains(&root)) {
                cycles.push(std::mem::take(&mut component));
            } else {
                component.clear();
            }
        }
        (Self { users, cycles }, finished)
    }

    pub(crate) fn users(&self, node: N) -> &[N] {
        self.users.get(&node).map_or(&[], Vec::as_slice)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn separate_cycles_from_users_leaves_and_repeated_edges() {
        let [a, b, c, d, e, external] = [0, 1, 2, 3, 4, 5].map(DefId::new);
        let edges = [vec![b, c], vec![c, c, d], vec![b], vec![d], vec![external]];
        let mut graph = Dependencies::build([a, b, c, d, e], |node| {
            edges
                .get(node.raw() as usize)
                .into_iter()
                .flatten()
                .copied()
        });
        for component in &mut graph.cycles {
            component.sort_unstable();
        }
        graph.cycles.sort_unstable();
        assert_eq!(graph.cycles, [vec![b, c], vec![d]]);
        assert_eq!(graph.users(c), &[a, b]);
        assert_eq!(graph.users(external), &[e]);
    }

    #[test]
    fn deep_chain_needs_no_recursive_compiler_calls() {
        let graph = Dependencies::build([DefId::new(0)], |id| {
            (id.raw() < 30_000).then(|| DefId::new(id.raw() + 1))
        });
        assert!(graph.cycles.is_empty());
        assert_eq!(graph.users(DefId::new(30_000)), &[DefId::new(29_999)]);
    }
}
