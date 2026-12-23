//! Trial deletion for a frozen actor graph. The graph only uses object
//! addresses as identities. The collector owns the pins and field access.

use super::{Object, exclusively_internal, gate::Set};

#[cfg(kani)]
use crate::kani_proofs::bounded::Map as HashMap;
#[cfg(not(kani))]
use std::collections::HashMap;

pub(crate) struct Node {
    pub(crate) edges: Vec<Object>,
    pub(crate) incoming: usize,
    pub(crate) pinned: bool,
    live: bool,
}

impl Node {
    /// A member whose references all come from the group and the collector.
    #[cfg(any(kani, test, feature = "kani-check"))]
    pub(crate) fn new(edges: Vec<Object>, incoming: usize, pinned: bool) -> Self {
        Self {
            edges,
            incoming,
            pinned,
            live: false,
        }
    }
}

pub(crate) type Graph = HashMap<Object, Node>;

/// Each registry entry supplies one collector pin. Every later discovery
/// through a field adds one incoming claim, even for a duplicate or a loop.
/// Opaque and busy objects are boundaries. Skipping their outgoing fields
/// makes their references count as external claims on the target objects.
pub(crate) fn isolated(
    pins: &[Object],
    visit: impl Fn(Object) -> Option<Vec<Object>>,
    count: impl Fn(Object) -> isize,
) -> Graph {
    let mut graph = Graph::new();
    let mut work = Vec::new();
    let include = |obj, pinned: bool, work: &mut Vec<Object>| {
        let outgoing = visit(obj);
        let live = outgoing.is_none();
        let edges = outgoing.unwrap_or_default();
        work.extend_from_slice(&edges);
        Node {
            edges,
            incoming: usize::from(!pinned),
            pinned,
            live,
        }
    };
    for &root in pins {
        graph.insert(root, include(root, true, &mut work));
    }
    while let Some(child) = work.pop() {
        if let Some(node) = graph.get_mut(&child) {
            node.incoming += 1;
        } else {
            graph.insert(child, include(child, false, &mut work));
        }
    }

    // A client keeps the entire reachable subgraph alive. Only the final
    // recheck in the collector excludes concurrent retains.
    for (&obj, node) in &graph {
        if !node.live && !exclusively_internal(count(obj), node.incoming, node.pinned) {
            work.push(obj);
        }
    }
    while let Some(obj) = work.pop() {
        if let Some(node) = graph.get_mut(&obj)
            && !node.live
        {
            node.live = true;
            work.extend_from_slice(&node.edges);
        }
    }
    graph.retain(|_, node| !node.live);
    graph
}

/// Adds the members among `from` to `alive`, with all that they lead to. This
/// uses only the records of the search. An object that a task has reported
/// may be gone already.
pub(crate) fn set_aside(graph: &Graph, alive: &mut Set<usize>, from: Set<usize>) {
    let mut work = Vec::new();
    for addr in from {
        let mut next = Some(core::ptr::without_provenance_mut(addr));
        while let Some(obj) = next {
            if let Some(node) = graph.get(&obj)
                && alive.insert(obj.addr())
            {
                work.extend_from_slice(&node.edges);
            }
            next = work.pop();
        }
    }
}

// The same for members without strong fields. The proofs of the comparison use
// this, and proof_actor_edges_singleton compares it with the real one.
#[cfg(any(kani, feature = "kani-check"))]
pub(crate) fn set_aside_leaves(graph: &Graph, alive: &mut Set<usize>, from: Set<usize>) {
    for addr in from {
        if let Some(node) = graph.get(&core::ptr::without_provenance_mut(addr)) {
            assert!(node.edges.is_empty());
            alive.insert(addr);
        }
    }
}

// Bound the safe graph walk to a single pin with no outgoing fields for
// the unsafe collector proof. Exercise both production callbacks. Reject
// any fixture outside this domain rather than assuming it away.
#[cfg(any(kani, feature = "kani-check"))]
pub(crate) fn singleton(
    pins: &[Object],
    visit: impl Fn(Object) -> Option<Vec<Object>>,
    count: impl Fn(Object) -> isize,
) -> Graph {
    assert!(pins.len() == 1);
    let obj = pins[0];
    let edges = visit(obj);
    assert!(edges.as_ref().is_some_and(Vec::is_empty));
    let mut graph = Graph::new();
    let word = count(obj);
    assert!(word == -1 || word == -2);
    if word == -1 {
        graph.insert(obj, Node::new(Vec::new(), 0, true));
    }
    graph
}

#[cfg(test)]
mod tests {
    use super::*;

    // Three vertices let a client preserve a cycle through a third party.
    // The oracle computes reachability by transitive closure, independently
    // of reference counts, discovery order and the collector worklist.
    #[test]
    fn compare_to_reachability_with_clients_pins_and_busy_boundaries() {
        let ids: [Object; 3] = [1usize, 2, 3].map(core::ptr::without_provenance_mut);
        let masks = 0u16..512;
        for shape in masks {
            // Native runs every graph. Miri exercises a smaller selection.
            if cfg!(miri) && !matches!(shape, 0 | 0o124 | 0o533 | 0o777) {
                continue;
            }
            let mut reachable = [1u8, 2, 4];
            let mut incoming = [0isize; 3];
            let mut outgoing = [Vec::new(), Vec::new(), Vec::new()];
            for (i, fields) in outgoing.iter_mut().enumerate() {
                for (j, &child) in ids.iter().enumerate() {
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
                let pins = ids
                    .into_iter()
                    .filter(|id| roots & (1 << (id.addr() - 1)) != 0)
                    .collect::<Vec<_>>();
                for clients in 0u8..8 {
                    for opaque in 0u8..8 {
                        let visit = |id: Object| {
                            let i = id.addr() - 1;
                            (opaque & (1 << i) == 0).then(|| outgoing[i].clone())
                        };
                        let count = |id: Object| {
                            let i = id.addr() - 1;
                            let pin = roots & (1 << i) != 0;
                            let client = clients & (1 << i) != 0;
                            let total = incoming[i] + isize::from(pin) + isize::from(client);
                            if pin { -total } else { total }
                        };
                        let actual = isolated(&pins, visit, count);
                        // Unseen owners and active turns both keep their
                        // descendants alive even when the scan skips them.
                        let live = closure(clients | opaque | !closure(roots));
                        for (i, id) in ids.iter().enumerate() {
                            let node = actual.get(id);
                            assert_eq!(
                                node.is_none(),
                                live & (1 << i) != 0,
                                "vertex {i}, graph {shape:o}, pins {roots:b}, clients {clients:b}, busy {opaque:b}"
                            );
                            if let Some(node) = node {
                                assert_eq!(node.edges, outgoing[i]);
                                assert_eq!(node.incoming, incoming[i] as usize);
                                assert_eq!(node.pinned, roots & (1 << i) != 0);
                            }
                        }
                        // A member that a task reports is alive with all the
                        // members that it leads to, and no other is.
                        for reports in 1u8..8 {
                            let addrs =
                                |set: u8| (1..=3).filter(move |i| set & (1 << (i - 1)) != 0);
                            let mut alive = Set::new();
                            set_aside(&actual, &mut alive, addrs(reports).collect());
                            assert_eq!(alive, addrs(closure(reports & !live) & !live).collect());
                        }
                    }
                }
            }
        }
    }
}
