//! Trial deletion for the objects that idle actors lead to. The graph uses
//! addresses only as names. The search reads the objects themselves.

#[cfg(not(kani))]
use super::{exclusively_internal, gate::Set};
#[cfg(not(kani))]
use std::collections::HashMap;

use super::Object;

/// What the search knows about one object.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum State {
    /// Its fields are read up to this position. Only an array or a table can
    /// be read in part.
    Unread(usize),
    Read,
    /// Somebody uses it, or may use it. The search does not touch it again.
    Alive,
}

pub(crate) struct Node {
    pub(crate) edges: Vec<Object>,
    pub(crate) incoming: usize,
    pub(crate) state: State,
}

/// The objects found so far, in the order in which they are read. Kani uses
/// the small one in `kani_proofs::graph`.
#[cfg(not(kani))]
pub(crate) struct Graph {
    nodes: HashMap<Object, Node>,
    order: Vec<Object>,
    /// The addresses that became [`State::Alive`] after [`Graph::members`].
    revived: Option<Set<usize>>,
}

#[cfg(not(kani))]
impl Graph {
    /// Each root is an actor that nobody has called yet since it was noted.
    pub(crate) fn new(roots: Vec<Object>) -> Self {
        let mut graph = Self {
            nodes: HashMap::new(),
            order: Vec::new(),
            revived: None,
        };
        for root in roots {
            graph.find(root);
        }
        graph
    }

    fn find(&mut self, obj: Object) -> &mut Node {
        let order = &mut self.order;
        self.nodes.entry(obj).or_insert_with(|| {
            order.push(obj);
            Node {
                edges: Vec::new(),
                incoming: 0,
                state: State::Unread(0),
            }
        })
    }

    /// Makes room for `more` fields. A table that grows moves all its entries,
    /// which must not happen while a task waits for the desk.
    pub(crate) fn make_room(&mut self, next: usize, more: usize) {
        self.nodes.reserve(more);
        self.order.reserve(more);
        // A large array adds to the same list in every piece.
        if let Some(node) = self.at(next).and_then(|obj| self.nodes.get_mut(&obj)) {
            node.edges.reserve(more);
        }
    }

    #[cfg(test)]
    pub(super) fn capacity(&self) -> (usize, usize) {
        (self.nodes.capacity(), self.order.capacity())
    }

    pub(crate) fn at(&self, index: usize) -> Option<Object> {
        self.order.get(index).copied()
    }

    pub(crate) fn len(&self) -> usize {
        self.order.len()
    }

    pub(crate) fn state(&self, obj: Object) -> State {
        self.nodes.get(&obj).map_or(State::Alive, |node| node.state)
    }

    #[cfg(all(test, feature = "kani-check"))]
    pub(crate) fn edges(&self, obj: Object) -> &[Object] {
        self.nodes.get(&obj).map_or(&[], |node| &node.edges)
    }

    /// Records fields of `parent`. Each counts as one claim, also a second one
    /// that leads to the same object, or one that leads back to `parent`.
    pub(crate) fn add(&mut self, parent: Object, edges: &[Object], state: State) {
        for &child in edges {
            self.find(child).incoming += 1;
        }
        if let Some(node) = self.nodes.get_mut(&parent) {
            node.edges.extend_from_slice(edges);
            node.state = state;
        }
    }

    /// Sets the objects in `from` aside, with all that they lead to so far.
    /// One of them may be gone already.
    pub(crate) fn keep(&mut self, from: impl IntoIterator<Item = Object>) {
        let mut work = Vec::new();
        for first in from {
            let mut next = Some(first);
            while let Some(obj) = next {
                if let Some(node) = self.nodes.get_mut(&obj)
                    && node.state != State::Alive
                {
                    node.state = State::Alive;
                    if let Some(revived) = &mut self.revived {
                        revived.insert(obj.addr());
                    }
                    work.extend_from_slice(&node.edges);
                }
                next = work.pop();
            }
        }
    }

    /// [`Self::keep`] for the addresses that tasks reported.
    pub(crate) fn keep_reported(&mut self, reports: Set<usize>) {
        self.keep(reports.into_iter().map(core::ptr::without_provenance_mut));
    }

    /// Whether claims from outside the graph hold this object.
    pub(crate) fn is_claimed(&self, obj: Object, count: isize) -> bool {
        self.nodes
            .get(&obj)
            .is_none_or(|node| !exclusively_internal(count, node.incoming))
    }

    /// The addresses of all objects that are not alive. From now on, collect
    /// those that turn out to be alive after all.
    pub(crate) fn members(&mut self) -> Set<usize> {
        self.revived = Some(Set::default());
        self.nodes
            .iter()
            .filter(|(_, node)| node.state != State::Alive)
            .map(|(obj, _)| obj.addr())
            .collect()
    }

    pub(crate) fn take_revived(&mut self) -> Set<usize> {
        self.revived.take().unwrap_or_default()
    }

    /// Removes a dead object. The rest of the graph is not used again.
    pub(crate) fn take_dead(&mut self, obj: Object) -> Option<Node> {
        self.nodes
            .remove(&obj)
            .filter(|node| node.state != State::Alive)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const IDS: [Object; 3] = [
        core::ptr::without_provenance_mut(1),
        core::ptr::without_provenance_mut(2),
        core::ptr::without_provenance_mut(3),
    ];

    fn bit(obj: Object) -> u8 {
        1 << (obj.addr() - 1)
    }

    /// What the search does with the graph, one object for each step. A task
    /// can report an object after any step. Only what the search has found
    /// carries a note, so nobody reports another one. Returns the dead ones
    /// and whether the report counted.
    fn search(
        roots: u8,
        visit: impl Fn(Object) -> Option<Vec<Object>>,
        count: impl Fn(Object) -> isize,
        report: Option<(usize, Object)>,
    ) -> (Graph, u8, bool) {
        let of = |set: u8| IDS.into_iter().filter(move |&id| set & bit(id) != 0);
        let mut graph = Graph::new(of(roots).collect());
        let mut reported = false;
        let mut steps = 0;
        let mut step = |graph: &mut Graph| {
            if let Some((at, obj)) = report
                && at == steps
                && graph.order.contains(&obj)
            {
                reported = true;
                graph.keep([obj]);
            }
            steps += 1;
        };
        let mut at = 0;
        while let Some(obj) = graph.at(at) {
            step(&mut graph);
            if graph.state(obj) != State::Alive {
                match visit(obj) {
                    Some(edges) => graph.add(obj, &edges, State::Read),
                    None => graph.keep([obj]),
                }
            }
            at += 1;
        }
        for at in 0..graph.len() {
            step(&mut graph);
            let obj = graph.order[at];
            if graph.state(obj) != State::Alive && graph.is_claimed(obj, count(obj)) {
                graph.keep([obj]);
            }
        }
        step(&mut graph);
        let dead = of(7).filter(|&id| graph.state(id) != State::Alive);
        let dead = dead.fold(0, |set, id| set | bit(id));
        (graph, dead, reported)
    }

    // Three vertices let a client preserve a cycle through a third party.
    // The oracle computes reachability by transitive closure, independently
    // of reference counts, discovery order and the collector worklist.
    #[test]
    fn compare_to_reachability_with_clients_reports_and_busy_boundaries() {
        for shape in 0u16..512 {
            // Native runs every graph. Miri exercises a smaller selection.
            if cfg!(miri) && !matches!(shape, 0 | 0o124 | 0o533 | 0o777) {
                continue;
            }
            let mut reachable = [1u8, 2, 4];
            let mut incoming = [0isize; 3];
            let mut outgoing = [Vec::new(), Vec::new(), Vec::new()];
            for (i, fields) in outgoing.iter_mut().enumerate() {
                for (j, &child) in IDS.iter().enumerate() {
                    if shape & (1 << (3 * i + j)) == 0 {
                        continue;
                    }
                    // Repeat alternating edges to distinguish two physical
                    // fields from two paths through the same allocation.
                    let claims = 1 + (i + j) % 2;
                    fields.extend(std::iter::repeat_n(child, claims));
                    incoming[j] += claims as isize;
                    reachable[i] |= 1 << j;
                }
            }
            for via in 0..3 {
                for i in 0..3 {
                    if reachable[i] & (1 << via) != 0 {
                        reachable[i] |= reachable[via];
                    }
                }
            }
            let closure = |seeds: u8| {
                (0..3)
                    .filter(|i| seeds & (1 << i) != 0)
                    .fold(0, |live, i| live | reachable[i])
            };
            for roots in 1u8..8 {
                for clients in 0u8..8 {
                    // An object that nothing refers to is not in the table.
                    if (0..3).any(|i| roots & !clients & (1 << i) != 0 && incoming[i] == 0) {
                        continue;
                    }
                    for opaque in 0u8..8 {
                        let visit = |id: Object| {
                            (opaque & bit(id) == 0).then(|| outgoing[id.addr() - 1].clone())
                        };
                        let count = |id: Object| {
                            let total =
                                incoming[id.addr() - 1] + isize::from(clients & bit(id) != 0);
                            if roots & bit(id) != 0 { -total } else { total }
                        };
                        // Unseen owners and active turns both keep their
                        // descendants alive even when the scan skips them.
                        let live = closure(clients | opaque | (!closure(roots) & 7));
                        let (graph, dead, _) = search(roots, visit, count, None);
                        assert_eq!(
                            dead,
                            !live & 7,
                            "graph {shape:o}, roots {roots:b}, clients {clients:b}, busy {opaque:b}"
                        );
                        for id in IDS.into_iter().filter(|&id| dead & bit(id) != 0) {
                            let node = &graph.nodes[&id];
                            assert_eq!(node.edges, outgoing[id.addr() - 1]);
                            assert_eq!(node.incoming, incoming[id.addr() - 1] as usize);
                        }
                        if clients != 0 || opaque != 0 {
                            continue;
                        }
                        // What a task reports is alive with all that it leads
                        // to, and nothing else is.
                        for at in 0..7 {
                            for id in IDS {
                                let (_, dead, known) = search(roots, visit, count, Some((at, id)));
                                let live = if known {
                                    live | reachable[id.addr() - 1]
                                } else {
                                    live
                                };
                                assert_eq!(dead, !live & 7, "{id:?} after {at}, graph {shape:o}");
                            }
                        }
                    }
                }
            }
        }
    }
}
