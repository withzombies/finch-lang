//! Shared graph traversal for publication and exclusive transfer. Both
//! operations preserve every strong count. Transfer alone can leave a
//! private class and the anonymous containers pointing to it task-local.

use core::sync::atomic::Ordering;

use finch_abi::{ObjHeader, TypeFlags};

use super::{
    actors::roots,
    cycles::collect_child_edge,
    header::{flip_local_header_to_shared, record_visit},
};
#[cfg(kani)]
use crate::kani_proofs::bounded::{Map as HashMap, Set as HashSet};
#[cfg(not(kani))]
use std::collections::{HashMap, HashSet};

type Object = *mut ObjHeader;

/// A container may hold a private class indirectly through other containers.
/// Follow their incoming edges back from those classes after discovery.
pub(crate) struct Privacy {
    // One contiguous edge list avoids a separate Vec for every child.
    // Each link points to the preceding container of that same child.
    holders: HashMap<usize, usize>,
    links: Vec<(usize, Option<usize>)>,
    private: Vec<usize>,
}

impl Privacy {
    pub(crate) fn new() -> Self {
        Self {
            holders: HashMap::new(),
            links: Vec::new(),
            private: Vec::new(),
        }
    }

    pub(crate) fn record(
        &mut self,
        owner: usize,
        flags: TypeFlags,
        children: impl IntoIterator<Item = usize>,
    ) {
        if flags.is_shareable() {
            return;
        }
        if flags.is_class() {
            self.private.push(owner);
            return;
        }
        for child in children {
            let previous = self.holders.insert(child, self.links.len());
            self.links.push((owner, previous));
        }
    }

    pub(crate) fn ancestors(mut self) -> HashSet<usize> {
        let mut local = HashSet::new();
        while let Some(address) = self.private.pop() {
            if !local.insert(address) {
                continue;
            }
            let mut next = self.holders.get(&address).copied();
            while let Some(index) = next {
                let (owner, previous) = self.links[index];
                self.private.push(owner);
                next = previous;
            }
        }
        local
    }
}

/// # Safety
/// The caller holds the root alive. No other task may use a local object that
/// the root reaches. The compiler ensures this. A positive count means that no
/// task has published the object, so only the task that made it, or received it
/// by `move`, has a path to it. The handoff pass emits this call in that task,
/// before the call that gives another task the root. It ends the sender's
/// aliases first and flushes the local suspects, which the MIR verifier
/// requires (MIR012, MIR013). Runtime code that publishes a value it was given
/// has the same duty.
///
/// Visitors report live strong fields without mutating their owner. A
/// transfer may leave private nodes local only if the sender gives them up.
// KANI: proof_publication_graph
#[cfg_attr(kani, kani::requires(crate::kani_proofs::arc::live_or_empty(root)))]
pub(super) unsafe fn publish<const TRANSFER: bool>(root: Object) {
    // SAFETY: The caller holds the root throughout this visit. A shared
    // subtree is already published, so its fields need no inspection.
    // KANI: proof_publication_graph
    if root.is_null() || unsafe { (*root).count.load(Ordering::Acquire) } <= 0 {
        return;
    }
    // SAFETY: The root is live and local, so its descriptor is readable.
    // KANI: proof_shared_edit_child
    let desc = unsafe { (*root).desc() };
    if !TRANSFER && desc.visit_strong.is_none() && desc.promote_children.is_none() {
        // A string needs none of the lists below.
        record_visit();
        // SAFETY: The root holds nothing. The caller is the only task with a
        // path to it.
        // KANI: proof_shared_edit_child
        unsafe { flip_local_header_to_shared(root) };
        return;
    }

    let mut work = Vec::with_capacity(16);
    let mut ordered = Vec::with_capacity(16);
    #[cfg(not(kani))]
    let mut visited = HashSet::with_capacity(16);
    #[cfg(kani)]
    let mut visited = HashSet::new();
    let mut privacy = TRANSFER.then(Privacy::new);
    work.push(root);
    while let Some(obj) = work.pop() {
        record_visit();
        // collect_child_edge filters null fields before they reach work.
        if !visited.insert(obj.addr()) {
            continue;
        }
        // SAFETY: Every object reached through the visitor has a live
        // incoming strong edge. Its count is read before its fields. The
        // caller is the only task with a path to it if that count is local.
        // KANI: proof_publication_graph
        let header = unsafe { &*obj };
        if header.count.load(Ordering::Acquire) <= 0 {
            continue;
        }
        ordered.push(obj);
        // SAFETY: A live object has a static descriptor with its own
        // payload offset. The visitor cannot outlive the work vector.
        // KANI: proof_publication_graph
        let (desc, payload) = unsafe {
            let desc = header.desc();
            (desc, obj.cast::<u8>().add(desc.payload_offset))
        };

        let first = work.len();
        if let Some(visit) = desc.visit_strong {
            visit(payload, collect_child_edge, (&raw mut work).cast());
        } else if !TRANSFER && let Some(promote) = desc.promote_children {
            promote(payload);
        }
        if let Some(plan) = &mut privacy {
            plan.record(
                obj.addr(),
                desc.flags,
                work[first..].iter().map(|ptr| ptr.addr()),
            );
        }
    }

    let private = privacy.map(Privacy::ancestors);
    let mut has_root = false;
    for &obj in &ordered {
        if private
            .as_ref()
            .is_some_and(|set| set.contains(&obj.addr()))
        {
            continue;
        }
        // SAFETY: Discovery recorded each local allocation once. No claim
        // has been released. Each header is unlinked before publication.
        // KANI: proof_publication_graph
        let desc = unsafe {
            flip_local_header_to_shared(obj);
            (*obj).desc()
        };
        has_root |= roots::can_close_cycle(desc);
    }
    if !has_root {
        return;
    }
    // The search may read an object from the moment that it is a root. By now
    // all that it leads to counts its owners atomically.
    for obj in ordered {
        // SAFETY: The caller still holds the root of this graph.
        // KANI: proof_publication_roots
        let is_due = unsafe {
            (*obj).is_shared(Ordering::Relaxed)
                && roots::can_close_cycle((*obj).desc())
                && !roots::enter(obj)
        };
        if is_due {
            super::actors::owe_search();
        }
    }
}
#[cfg(test)]
mod tests {
    use super::{Privacy, TypeFlags};

    // Compare the reverse edge list with repeated forward scans. On three
    // vertices we can enumerate self edges, diamonds and cycles, classifying
    // each vertex independently as a container, private class or shared leaf.
    #[test]
    fn containers_follow_private_descendants_even_through_cycles() {
        let flags = [
            TypeFlags::NONE,
            TypeFlags::IS_CLASS,
            TypeFlags::IS_CLASS.union(TypeFlags::SHAREABLE),
        ];
        for shape in 0..27 {
            // A small selection keeps the interpreter run bounded.
            let masks: Vec<usize> = if cfg!(miri) {
                vec![0, 0b011_110_110, 0b001_100_010, 0x1ff]
            } else {
                (0..512).collect()
            };
            for mask in masks {
                let mut graph = Privacy::new();
                let kinds = [shape % 3, shape / 3 % 3, shape / 9];
                let edges = |i: usize| (0..3).filter(move |j| mask & (1 << (3 * i + j)) != 0);
                for (i, kind) in kinds.into_iter().enumerate() {
                    // Duplicate each child to model aliased fields.
                    graph.record(i, flags[kind], edges(i).flat_map(|j| [j, j]));
                }
                let mut private = kinds.map(|k| k == 1);
                for _ in 0..3 {
                    for i in 0..3 {
                        if kinds[i] == 0 && edges(i).any(|j| private[j]) {
                            private[i] = true;
                        }
                    }
                }
                let actual = graph.ancestors();
                for (i, expected) in private.into_iter().enumerate() {
                    assert_eq!(actual.contains(&i), expected, "{kinds:?} {mask:09b} at {i}");
                }
            }
        }
    }
}
