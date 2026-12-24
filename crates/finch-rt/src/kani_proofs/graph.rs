//! The graph of the actor search for two objects with up to two fields each.
//! The solver cannot follow a map of lists that grow. The test at the end
//! compares this with the real graph. The search around it stays the real one.
//! A third object or field is a failed assertion.

use finch_abi::ObjHeader;

use crate::arc::actors::{
    exclusively_internal,
    gate::Set,
    graph::{Dead, State},
};

type Object = *mut ObjHeader;

struct Known {
    /// Null for a place that is still free, and for a field that is empty.
    obj: Object,
    edges: [Object; 2],
    incoming: usize,
    state: State,
    revived: bool,
}

/// Plain fields and conditions. An iterator over the two objects, or an index
/// that the solver does not know, made the proofs a hundred times slower.
pub(crate) struct Graph {
    first: Known,
    second: Known,
}

const FREE: Known = Known {
    obj: core::ptr::null_mut(),
    edges: [core::ptr::null_mut(); 2],
    incoming: 0,
    state: State::Unread(0),
    revived: false,
};

impl Graph {
    pub(crate) fn new(roots: Vec<Object>) -> Self {
        let mut graph = Self {
            first: FREE,
            second: FREE,
        };
        for &root in &roots {
            graph.find(root);
        }
        graph
    }

    fn get(&self, obj: Object) -> Option<&Known> {
        if self.first.obj == obj {
            Some(&self.first)
        } else if self.second.obj == obj {
            Some(&self.second)
        } else {
            None
        }
    }

    fn find(&mut self, obj: Object) -> &mut Known {
        let node = if self.first.obj.is_null() || self.first.obj == obj {
            &mut self.first
        } else {
            &mut self.second
        };
        assert!(
            node.obj.is_null() || node.obj == obj,
            "the graph has more than two objects"
        );
        node.obj = obj;
        node
    }

    #[cfg(kani)]
    pub(crate) fn add_roots(&mut self, roots: Vec<Object>) {
        for &root in &roots {
            self.find(root);
        }
    }

    /// `keep` has done all of it.
    pub(crate) fn settle(&mut self, _room: usize) -> bool {
        true
    }

    #[cfg(kani)]
    pub(crate) fn clear_some(&mut self, _room: usize) -> bool {
        false
    }

    pub(crate) fn at(&self, index: usize) -> Option<Object> {
        let obj = match index {
            0 => self.first.obj,
            1 => self.second.obj,
            _ => return None,
        };
        (!obj.is_null()).then_some(obj)
    }

    /// Every object, which only costs time.
    #[cfg(kani)]
    pub(crate) fn candidate(&self, index: usize) -> Option<Object> {
        self.at(index)
    }

    #[cfg(any(kani, test))]
    pub(crate) fn len(&self) -> usize {
        usize::from(!self.first.obj.is_null()) + usize::from(!self.second.obj.is_null())
    }

    pub(crate) fn state(&self, obj: Object) -> State {
        self.get(obj).map_or(State::Alive, |node| node.state)
    }

    pub(crate) fn add(&mut self, parent: Object, edges: &[Object], state: State) {
        for &child in edges {
            self.find(child).incoming += 1;
            let node = self.find(parent);
            if node.edges[0].is_null() {
                node.edges[0] = child;
            } else {
                assert!(node.edges[1].is_null(), "more than two fields");
                node.edges[1] = child;
            }
        }
        self.find(parent).state = state;
    }

    pub(crate) fn keep(&mut self, from: impl IntoIterator<Item = Object>) {
        for obj in from {
            self.keep_if(|node| node.obj == obj);
        }
    }

    fn keep_if(&mut self, wanted: impl Fn(&Known) -> bool) {
        let first = wanted(&self.first) && self.first.revive();
        let second = wanted(&self.second) && self.second.revive();
        // The only other object can lead back here and no further.
        if first && self.first.leads_to(&self.second) {
            self.second.revive();
        }
        if second && self.second.leads_to(&self.first) {
            self.first.revive();
        }
    }

    pub(crate) fn keep_reported(&mut self, reports: Set<usize>) {
        for addr in reports {
            self.keep_if(|node| node.obj.addr() == addr);
        }
    }

    pub(crate) fn is_claimed(&self, obj: Object, count: isize) -> bool {
        self.get(obj)
            .is_none_or(|node| !exclusively_internal(count, node.incoming))
    }

    pub(crate) fn begin_list(&mut self) {
        self.first.revived = false;
        self.second.revived = false;
    }

    /// `take_members` makes the whole list.
    pub(crate) fn list_some(&mut self, _room: usize) -> bool {
        false
    }

    pub(crate) fn take_members(&mut self) -> Set<usize> {
        self.collect(|node| node.state != State::Alive)
    }

    pub(crate) fn take_revived(&mut self) -> Set<usize> {
        self.collect(|node| node.revived)
    }

    fn collect(&self, wanted: impl Fn(&Known) -> bool) -> Set<usize> {
        let mut found = Set::default();
        if !self.first.obj.is_null() && wanted(&self.first) {
            found.insert(self.first.obj.addr());
        }
        if !self.second.obj.is_null() && wanted(&self.second) {
            found.insert(self.second.obj.addr());
        }
        found
    }

    /// Only tells when the next search is due, which no proof looks at.
    #[cfg(kani)]
    pub(crate) fn drop_edges(&mut self, _: &[Object]) -> usize {
        0
    }

    pub(crate) fn dead(&self, obj: Object) -> Option<Dead> {
        let node = self.get(obj)?;
        if node.state == State::Alive {
            return None;
        }
        let [one, two] = node.edges;
        let edges = if one.is_null() {
            Vec::new()
        } else if two.is_null() {
            vec![one]
        } else {
            vec![one, two]
        };
        Some(Dead {
            incoming: node.incoming,
            edges,
        })
    }
}

impl Known {
    fn revive(&mut self) -> bool {
        let new = self.state != State::Alive;
        self.state = State::Alive;
        self.revived |= new;
        new
    }

    fn leads_to(&self, other: &Self) -> bool {
        !other.obj.is_null() && (self.edges[0] == other.obj || self.edges[1] == other.obj)
    }
}

/// Up to two addresses. The number of them is a plain value, so the solver sees
/// at once that nobody has reported anything.
#[cfg(any(kani, test))]
#[derive(Default)]
pub(crate) struct Addresses<T = usize> {
    count: usize,
    first: T,
    second: T,
}

#[cfg(any(kani, test))]
impl Addresses {
    pub(crate) const fn new() -> Self {
        Self {
            count: 0,
            first: 0,
            second: 0,
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.count == 0
    }

    pub(crate) fn contains(&self, addr: &usize) -> bool {
        (self.count > 0 && self.first == *addr) || (self.count > 1 && self.second == *addr)
    }

    pub(crate) fn insert(&mut self, addr: usize) -> bool {
        if self.contains(&addr) {
            return false;
        }
        assert!(self.count < 2, "more than two addresses");
        if self.count == 0 {
            self.first = addr;
        } else {
            self.second = addr;
        }
        self.count += 1;
        true
    }
}

#[cfg(any(kani, test))]
impl Iterator for Addresses {
    type Item = usize;
    fn next(&mut self) -> Option<usize> {
        if self.count == 0 {
            return None;
        }
        self.count -= 1;
        Some(core::mem::replace(&mut self.first, self.second))
    }
}

#[cfg(any(kani, test))]
impl FromIterator<usize> for Addresses {
    fn from_iter<I: IntoIterator<Item = usize>>(iter: I) -> Self {
        let mut found = Self::new();
        for addr in iter {
            found.insert(addr);
        }
        found
    }
}

#[cfg(test)]
#[test]
fn small_set_agrees_with_the_real_one() {
    use std::collections::HashSet;
    for keys in [[4, 3, 4], [3, 4, 4], [4, 4, 3], [3, 3, 3]] {
        let (mut small, mut real) = (Addresses::new(), HashSet::new());
        assert!(small.is_empty());
        for key in keys {
            assert_eq!(small.insert(key), real.insert(key));
            for asked in 2..=5 {
                assert_eq!(small.contains(&asked), real.contains(&asked));
            }
            assert!(!small.is_empty());
        }
        let again: Addresses = keys.into_iter().collect();
        assert_eq!(again.collect::<HashSet<_>>(), real);
        assert_eq!(small.collect::<HashSet<_>>(), real);
    }
}

/// An empty list with room for four. Its room is a constant here, so the solver
/// does not follow all the ways in which a list can fail to grow.
#[cfg(kani)]
pub(crate) fn list<T>() -> Vec<T> {
    let room = Box::new([const { core::mem::MaybeUninit::<T>::uninit() }; 4]);
    // SAFETY: The box has the layout of four elements, and the length says
    // that none of them is initialized.
    unsafe { Vec::from_raw_parts(Box::into_raw(room).cast(), 0, 4) }
}

/// Every graph of two objects, read in every way, with one report at every
/// point. After each step both graphs must say the same.
#[cfg(test)]
#[test]
fn small_graph_agrees_with_the_real_one() {
    use crate::arc::actors::graph::Graph as Real;
    const IDS: [Object; 2] = [
        core::ptr::without_provenance_mut(8),
        core::ptr::without_provenance_mut(16),
    ];
    let fields: [&[Object]; 7] = [
        &[],
        &IDS[..1],
        &IDS[1..],
        &IDS,
        &[IDS[0], IDS[0]],
        &[IDS[1], IDS[1]],
        &[IDS[1], IDS[0]],
    ];
    let same = |small: &Graph, real: &Real| {
        assert_eq!(small.len(), real.len());
        for i in 0..3 {
            assert_eq!(small.at(i), real.at(i));
        }
        for obj in IDS {
            assert_eq!(small.state(obj), real.state(obj));
            let mut edges = small.get(obj).map_or(vec![], |node| node.edges.to_vec());
            edges.retain(|edge| !edge.is_null());
            assert_eq!(edges, real.edges(obj));
            for count in -5..=5 {
                assert_eq!(small.is_claimed(obj, count), real.is_claimed(obj, count));
            }
        }
    };
    for roots in 1..=2 {
        for case in 0..7 * 7 * 2 * 7 {
            // Miri exercises a smaller selection.
            if cfg!(miri) && case % 31 != 0 {
                continue;
            }
            let (first, second) = (fields[case % 7], fields[case / 7 % 7]);
            let in_use = case / 49 % 2 == 1;
            // One report before any of three steps, or none.
            let report = case / 98;
            let mut small = Graph::new(IDS[..roots].to_vec());
            let mut real = Real::new(IDS[..roots].to_vec());
            for (step, edges) in [first, second, &[]].into_iter().enumerate() {
                if report / 2 == step {
                    let obj = IDS[report % 2];
                    small.keep_reported(Set::from_iter([obj.addr()]));
                    real.keep_reported(Set::from_iter([obj.addr()]));
                    assert!(small.settle(1) && real.settle(usize::MAX));
                    same(&small, &real);
                }
                if step == 2 {
                    break;
                }
                let Some(obj) = real.at(step) else { continue };
                if real.state(obj) != State::Alive {
                    if in_use && step == 1 {
                        small.keep([obj]);
                        real.keep([obj]);
                        real.settle(usize::MAX);
                    } else {
                        small.add(obj, edges, State::Read);
                        real.add(obj, edges, State::Read);
                    }
                }
                same(&small, &real);
            }
            small.begin_list();
            real.begin_list();
            assert!(!small.list_some(3) && !real.list_some(3));
            let members = real.take_members();
            let expected = small.take_members();
            for obj in IDS {
                assert_eq!(
                    members.contains(&obj.addr()),
                    expected.contains(&obj.addr())
                );
            }
            if case % 3 == 0 {
                small.keep([IDS[1]]);
                real.keep([IDS[1]]);
                real.settle(usize::MAX);
            }
            assert_eq!(small.take_revived(), real.take_revived());
            for obj in IDS {
                let (small, real) = (small.dead(obj), real.dead(obj));
                assert_eq!(small.is_some(), real.is_some());
                if let (Some(small), Some(real)) = (small, real) {
                    assert_eq!(small.edges, real.edges);
                    assert_eq!(small.incoming, real.incoming);
                }
            }
        }
    }
}
