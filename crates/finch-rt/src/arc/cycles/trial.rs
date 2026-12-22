//! One local trial deletion. All objects and edges stay alive until
//! classification is complete and all weak links have been invalidated.
use super::{
    CycleColor, Entry, HashMap, ObjHeader, Ordering, Retired, collect_child_edge,
    is_traversable_gray_node, retire, suspect_classify_white_header,
};

type Object = *mut ObjHeader;

/// Per-pass scratch space. Each node has one count and one edge list. An
/// edge occurs once per physical reference, even for repeated fields.
pub(crate) struct Trial {
    pub(crate) counts: HashMap<usize, usize>,
    pub(crate) nodes: Vec<Object>,
    pub(crate) edges: HashMap<usize, Vec<Object>>,
}

impl Trial {
    pub(crate) fn new() -> Self {
        Self {
            counts: HashMap::new(),
            nodes: Vec::new(),
            edges: HashMap::new(),
        }
    }

    /// Queue each traversable object once. Roots themselves cost no trial
    /// references. Every internal edge does, including edges to known nodes.
    ///
    /// # Safety
    /// The task owns the root or the visitor has delivered a live child.
    /// The object's strong count includes every incoming strong field.
    // KANI: proof_cycle_trace_root
    unsafe fn discover(&mut self, obj: Object, edge: bool, work: &mut Vec<Object>) {
        // SAFETY: Null fields have no claim. Every other object is live.
        // KANI: proof_cycle_trace_root
        if obj.is_null() || !unsafe { is_traversable_gray_node(obj) } {
            return;
        }
        let addr = obj.addr();
        if let Entry::Vacant(slot) = self.counts.entry(addr) {
            // SAFETY: We just established a live, task-local header.
            // KANI: proof_cycle_trace_root
            let header = unsafe { &*obj };
            slot.insert(header.count.load(Ordering::Relaxed) as usize);
            header.set_cycle_color(CycleColor::Gray);
            self.nodes.push(obj);
            work.push(obj);
        }
        if edge && let Some(rem) = self.counts.get_mut(&addr) {
            debug_assert!(
                *rem > 0,
                "cycle collector trial-deletion scratch count underflow"
            );
            *rem = rem.saturating_sub(1);
        }
    }

    /// # Safety
    /// All roots belong to this task. Each visitor must report exactly its
    /// live strong fields, without mutating the graph or reentering tracing.
    // KANI: proof_cycle_trace_root
    pub(crate) unsafe fn trace(roots: Vec<Object>) -> Self {
        let mut trial = Self::new();
        let mut work = Vec::new();
        for root in roots {
            // SAFETY: The task owns the root and its initial count.
            // KANI: proof_cycle_trace_root
            unsafe { trial.discover(root, false, &mut work) };
        }
        while let Some(obj) = work.pop() {
            // SAFETY: Only live local objects can enter the work list.
            // KANI: proof_cycle_trace_root
            unsafe { trial.trace_fields(obj, &mut work) };
        }
        trial
    }

    /// Record each physical edge, including duplicates, before teardown.
    ///
    /// # Safety
    /// The task owns this newly popped local node and its unchanged graph.
    /// Its visitor must report every strong field exactly once.
    // KANI: proof_cycle_trace
    pub(crate) unsafe fn trace_fields(&mut self, obj: Object, work: &mut Vec<Object>) {
        let mut children: Vec<Object> = Vec::new();
        // SAFETY: The static descriptor provides an in-bounds payload offset
        // and a synchronous visitor. Each child remains live during the pass.
        // KANI: proof_cycle_trace
        unsafe {
            let desc = (*obj).desc();
            if let Some(visit) = desc.visit_strong {
                let payload = obj.cast::<u8>().add(desc.payload_offset);
                visit(payload, collect_child_edge, (&raw mut children).cast());
            }
            for &child in &children {
                self.discover(child, true, work);
            }
        }
        self.edges.insert(obj.addr(), children);
    }

    /// A positive remainder is a claim from outside the trial. Protect the
    /// entire reachable component, including descendants with zero remainder.
    ///
    /// # Safety
    /// The graph and all of its physical edges are still live and unchanged
    /// since tracing. The collector owns every indexed local header.
    // KANI: proof_cycle_root_survives
    pub(crate) unsafe fn mark_reachable(&self) {
        let mut work = Vec::new();
        for &obj in &self.nodes {
            if self.counts.get(&obj.addr()).copied().unwrap_or(0) > 0 {
                // SAFETY: Every traced node remains live until retirement.
                // KANI: proof_cycle_root_survives
                unsafe { (*obj).set_cycle_color(CycleColor::Black) };
                work.push(obj);
            }
        }
        while let Some(obj) = work.pop() {
            if let Some(children) = self.edges.get(&obj.addr()) {
                for &child in children {
                    // SAFETY: Every indexed child belongs to this unchanged graph.
                    // KANI: proof_cycle_root_survives
                    unsafe { self.protect_child(child, &mut work) };
                }
            }
        }
    }

    /// Each newly protected child adds one job. A second physical edge
    /// must not revisit it, even in a ring.
    ///
    /// # Safety
    /// Indexed children are live and local. Their fields remain stable
    /// throughout the reachability pass.
    // KANI: proof_cycle_reachable_child
    pub(crate) unsafe fn protect_child(&self, child: Object, work: &mut Vec<Object>) {
        if self.counts.contains_key(&child.addr()) {
            // SAFETY: The index excludes shared and acyclic boundaries.
            // KANI: proof_cycle_reachable_child
            let hdr = unsafe { &*child };
            if hdr.cycle_color() != CycleColor::Black {
                hdr.set_cycle_color(CycleColor::Black);
                work.push(child);
            }
        }
    }

    /// # Safety
    /// `mark_reachable` finished on this unchanged graph. No field can be
    /// released until this operation has pinned every remaining member.
    // KANI: proof_cycle_last_owner
    pub(crate) unsafe fn retire_unreachable(mut self) -> Vec<Retired> {
        let mut retired = Vec::new();
        for obj in self.nodes {
            // SAFETY: All nodes are still live. Only internal claims remain
            // on white nodes. Their captured edge lists preserve multiplicity.
            // KANI: proof_cycle_last_owner
            unsafe {
                if let Some(incoming) = suspect_classify_white_header(obj) {
                    let children = self.edges.remove(&obj.addr()).unwrap_or_default();
                    retired.push(retire(obj, incoming, children));
                }
            }
        }
        retired
    }
}
