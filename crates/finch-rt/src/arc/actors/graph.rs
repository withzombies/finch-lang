//! Trial deletion for the objects that idle actors lead to. The graph uses
//! addresses only as names. The search reads the objects themselves.
//!
//! A worker does one short piece at a time, so nothing here may take longer in
//! a large graph. The lists consist of chunks that never move, and the index
//! is a tree. A hash table would move all its entries when it grows.

#[cfg(not(kani))]
use super::{
    exclusively_internal,
    gate::{List, Set},
};
#[cfg(not(kani))]
use std::cell::Cell;
#[cfg(not(kani))]
use std::collections::BTreeMap;
#[cfg(not(kani))]
use std::ops::Bound;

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

/// A dead object with the fields that the search has read.
pub(crate) struct Dead {
    pub(crate) incoming: usize,
    pub(crate) edges: Vec<Object>,
}

/// A list that grows without moving what it holds.
#[cfg(not(kani))]
pub(crate) struct Chunks<T>(Vec<Vec<T>>);

/// Small under Miri, so that short tests cross from one chunk to the next.
#[cfg(not(kani))]
const CHUNK: usize = if cfg!(miri) { 16 } else { 1024 };

#[cfg(not(kani))]
impl<T> Chunks<T> {
    pub(crate) const fn new() -> Self {
        Self(Vec::new())
    }

    pub(crate) fn len(&self) -> usize {
        self.0
            .last()
            .map_or(0, |last| (self.0.len() - 1) * CHUNK + last.len())
    }

    pub(crate) fn push(&mut self, item: T) {
        match self.0.last_mut() {
            Some(last) if last.len() < CHUNK => last.push(item),
            _ => {
                let mut chunk = Vec::with_capacity(CHUNK);
                chunk.push(item);
                self.0.push(chunk);
            }
        }
    }

    pub(crate) fn get(&self, at: usize) -> Option<&T> {
        self.0.get(at / CHUNK)?.get(at % CHUNK)
    }

    fn get_mut(&mut self, at: usize) -> Option<&mut T> {
        self.0.get_mut(at / CHUNK)?.get_mut(at % CHUNK)
    }

    /// Frees one chunk. Returns false if there was none.
    fn drop_some(&mut self) -> bool {
        self.0.pop().is_some()
    }
}

#[cfg(not(kani))]
struct Node {
    obj: Object,
    /// Its fields are this part of [`Graph::edges`]. The search reads one
    /// object after the other, so they lie next to each other.
    first: usize,
    fields: usize,
    incoming: usize,
    state: State,
}

/// The objects found so far, in the order in which they are read. Kani uses
/// the small one in `kani_proofs::graph`.
#[cfg(not(kani))]
pub(crate) struct Graph {
    nodes: Chunks<Node>,
    edges: Chunks<Object>,
    places: BTreeMap<usize, usize>,
    /// The place that was looked up last. The phases go through all places and
    /// ask several things about each.
    last: Cell<usize>,
    /// Objects that are alive, and the first field that may lead to one that
    /// does not know it yet.
    open: Vec<(usize, usize)>,
    /// The addresses that were not alive when they were listed.
    members: List,
    listed: Option<usize>,
    /// Their places.
    candidates: Chunks<usize>,
    /// The addresses that became [`State::Alive`] since the listing began.
    revived: Option<Set<usize>>,
}

#[cfg(not(kani))]
impl Graph {
    /// Each root is an actor that nobody has called yet since it was noted.
    pub(crate) fn new(roots: Vec<Object>) -> Self {
        let mut graph = Self {
            nodes: Chunks::new(),
            edges: Chunks::new(),
            places: BTreeMap::new(),
            last: Cell::new(0),
            open: Vec::new(),
            members: List::default(),
            listed: None,
            candidates: Chunks::new(),
            revived: None,
        };
        graph.add_roots(roots);
        graph
    }

    pub(crate) fn add_roots(&mut self, roots: Vec<Object>) {
        for root in roots {
            self.find(root);
        }
    }

    /// The place of this object, which it gets now if it is new.
    fn find(&mut self, obj: Object) -> usize {
        let place = self.nodes.len();
        let found = *self.places.entry(obj.addr()).or_insert(place);
        if found == place {
            self.nodes.push(Node {
                obj,
                first: 0,
                fields: 0,
                incoming: 0,
                state: State::Unread(0),
            });
        }
        found
    }

    fn place(&self, addr: usize) -> Option<usize> {
        let last = self.last.get();
        if self
            .nodes
            .get(last)
            .is_some_and(|node| node.obj.addr() == addr)
        {
            return Some(last);
        }
        self.places.get(&addr).copied()
    }

    fn node(&self, obj: Object) -> Option<&Node> {
        self.nodes.get(self.place(obj.addr())?)
    }

    pub(crate) fn at(&self, index: usize) -> Option<Object> {
        self.last.set(index);
        self.nodes.get(index).map(|node| node.obj)
    }

    pub(crate) fn candidate_count(&self) -> usize {
        self.candidates.len()
    }

    /// The objects that were not alive when they were listed.
    pub(crate) fn candidate(&self, index: usize) -> Option<Object> {
        self.at(*self.candidates.get(index)?)
    }

    pub(crate) fn len(&self) -> usize {
        self.nodes.len()
    }

    pub(crate) fn state(&self, obj: Object) -> State {
        self.node(obj).map_or(State::Alive, |node| node.state)
    }

    fn edges_of(&self, node: &Node) -> impl Iterator<Item = Object> {
        (node.first..node.first + node.fields).filter_map(|at| self.edges.get(at).copied())
    }

    #[cfg(test)]
    pub(crate) fn edges(&self, obj: Object) -> Vec<Object> {
        self.node(obj)
            .map_or(Vec::new(), |node| self.edges_of(node).collect())
    }

    /// Records fields of `parent`. Each counts as one claim, also a second one
    /// that leads to the same object, or one that leads back to `parent`. No
    /// other object may be read before `parent` is complete.
    pub(crate) fn add(&mut self, parent: Object, edges: &[Object], state: State) {
        let first = self.edges.len();
        for &child in edges {
            let place = self.find(child);
            if let Some(node) = self.nodes.get_mut(place) {
                node.incoming += 1;
            }
            self.edges.push(child);
        }
        if let Some(place) = self.place(parent.addr())
            && let Some(node) = self.nodes.get_mut(place)
        {
            if node.fields == 0 {
                node.first = first;
            }
            debug_assert!(node.first + node.fields == first || edges.is_empty());
            node.fields += edges.len();
            node.state = state;
        }
    }

    /// Sets the objects in `from` aside. One of them may be gone already. What
    /// they led to when the search read them follows in [`Self::settle`]. That
    /// may differ from what their fields say now, and only the former is right.
    pub(crate) fn keep(&mut self, from: impl IntoIterator<Item = Object>) {
        for obj in from {
            self.set_aside(obj.addr());
        }
    }

    /// [`Self::keep`] for the addresses that tasks reported.
    pub(crate) fn keep_reported(&mut self, reports: Set<usize>) {
        for addr in reports {
            self.set_aside(addr);
        }
    }

    fn set_aside(&mut self, addr: usize) {
        if let Some(place) = self.place(addr)
            && let Some(node) = self.nodes.get_mut(place)
            && node.state != State::Alive
        {
            node.state = State::Alive;
            self.open.push((place, 0));
            if let Some(revived) = &mut self.revived {
                revived.insert(addr);
            }
        }
    }

    /// Sets aside what the objects that are alive lead to, by the recorded
    /// fields, and looks at up to
    /// `room` fields for that. Returns whether nothing is left to do. Until
    /// then the search may not touch any object.
    pub(crate) fn settle(&mut self, room: usize) -> bool {
        let mut room = room;
        while let Some((place, from)) = self.open.pop() {
            let Some(node) = self.nodes.get(place) else {
                continue;
            };
            let (first, fields) = (node.first, node.fields);
            let until = fields.min(from.saturating_add(room));
            if until < fields {
                self.open.push((place, until));
            }
            for at in first + from..first + until {
                if let Some(child) = self.edges.get(at).copied() {
                    self.set_aside(child.addr());
                }
            }
            // An object without fields costs something too.
            room = room.saturating_sub((until - from).max(1));
            if room == 0 {
                break;
            }
        }
        self.open.is_empty()
    }

    /// Whether claims from outside the graph hold this object.
    pub(crate) fn is_claimed(&self, obj: Object, count: isize) -> bool {
        self.node(obj)
            .is_none_or(|node| !exclusively_internal(count, node.incoming))
    }

    /// Starts a list of all objects that are not alive. From now on, collect
    /// those that turn out to be alive after all.
    pub(crate) fn begin_list(&mut self) {
        self.revived = Some(Set::new());
        self.members = List::default();
        self.candidates = Chunks::new();
        self.listed = None;
    }

    /// Lists some more, up to `room`. Returns whether there are others left.
    pub(crate) fn list_some(&mut self, room: usize) -> bool {
        let from = self.listed.map_or(Bound::Unbounded, Bound::Excluded);
        let mut looked_at = 0;
        for (&addr, &place) in self.places.range((from, Bound::Unbounded)).take(room) {
            looked_at += 1;
            self.listed = Some(addr);
            if self
                .nodes
                .get(place)
                .is_some_and(|node| node.state != State::Alive)
            {
                self.members.push(addr);
                self.candidates.push(place);
            }
        }
        looked_at == room
    }

    pub(crate) fn take_members(&mut self) -> List {
        core::mem::take(&mut self.members)
    }

    pub(crate) fn take_revived(&mut self) -> Set<usize> {
        self.revived.take().unwrap_or_default()
    }

    /// The fields of a dead object. The graph stays as it is.
    pub(crate) fn dead(&self, obj: Object) -> Option<Dead> {
        let node = self.node(obj)?;
        (node.state != State::Alive).then(|| Dead {
            incoming: node.incoming,
            edges: self.edges_of(node).collect(),
        })
    }

    /// The edges of a dead object go. Returns how many objects that were set
    /// aside nothing leads to any more. The search leaves an object with a hook
    /// to its last claim, so this is most often the end of one too. No count of
    /// a dead object changes.
    pub(crate) fn drop_edges(&mut self, edges: &[Object]) -> usize {
        let mut left = 0;
        for child in edges {
            if let Some(place) = self.place(child.addr())
                && let Some(node) = self.nodes.get_mut(place)
                && node.state == State::Alive
            {
                node.incoming = node.incoming.saturating_sub(1);
                left += usize::from(node.incoming == 0);
            }
        }
        left
    }

    /// Frees some of its memory. Returns whether there is more. The graph is
    /// not used again.
    pub(crate) fn clear_some(&mut self, room: usize) -> bool {
        for _ in 0..room {
            if self.places.pop_first().is_none() {
                break;
            }
        }
        let nodes = self.nodes.drop_some() | self.candidates.drop_some();
        self.edges.drop_some() || nodes || !self.places.is_empty()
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
                && graph.places.contains_key(&obj.addr())
            {
                reported = true;
                graph.keep([obj]);
                graph.settle(usize::MAX);
            }
            steps += 1;
        };
        let mut at = 0;
        while let Some(obj) = graph.at(at) {
            step(&mut graph);
            if graph.state(obj) != State::Alive {
                match visit(obj) {
                    Some(edges) => graph.add(obj, &edges, State::Read),
                    None => {
                        graph.keep([obj]);
                        graph.settle(usize::MAX);
                    }
                }
            }
            at += 1;
        }
        for at in 0..graph.len() {
            step(&mut graph);
            let Some(obj) = graph.at(at) else { break };
            if graph.state(obj) != State::Alive && graph.is_claimed(obj, count(obj)) {
                graph.keep([obj]);
                graph.settle(usize::MAX);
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
                            let node = graph.dead(id).unwrap();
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

    // A piece must stay short, so each call does what `room` says and no more.
    #[test]
    fn a_long_chain_is_set_aside_and_listed_in_pieces() {
        let id = |n: usize| core::ptr::without_provenance_mut::<finch_abi::ObjHeader>(n + 1);
        let count = 3 * CHUNK + 7;
        let mut graph = Graph::new(vec![id(0)]);
        // The first object leads to all others, and each to the next.
        for part in (1..count).collect::<Vec<_>>().chunks(100) {
            let edges: Vec<_> = part.iter().map(|&n| id(n)).collect();
            graph.add(id(0), &edges, State::Read);
        }
        for n in 1..count {
            graph.add(id(n), &[id((n + 1) % count)], State::Read);
        }
        assert_eq!(graph.len(), count);
        assert_eq!(graph.edges(id(0)).len(), count - 1);
        let alive = |graph: &Graph| {
            let all = (0..count).filter(|&n| graph.state(id(n)) == State::Alive);
            all.count()
        };
        let mut pieces = 0;
        graph.begin_list();
        while graph.list_some(10) {
            pieces += 1;
        }
        assert_eq!(pieces, count / 10);
        let members = graph.take_members();
        assert!((1..=count).all(|addr| members.contains(&addr)));
        assert!(!members.contains(&0) && !members.contains(&(count + 1)));
        graph.keep([id(0)]);
        let mut before = alive(&graph);
        assert_eq!(before, 1);
        while !graph.settle(10) {
            let now = alive(&graph);
            assert!(now - before <= 10);
            before = now;
        }
        assert_eq!(alive(&graph), count);
        assert_eq!(graph.take_revived().len(), count);
        let mut pieces = 1;
        while graph.clear_some(CHUNK) {
            pieces += 1;
        }
        assert!(pieces >= 4 && graph.len() == 0);
    }
}
