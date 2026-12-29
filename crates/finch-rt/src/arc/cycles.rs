//! Per-task Bacon–Rajan trial-deletion cycle collector (`guide/src/structs-and-classes.md#breaking-reference-cycles-with-weak-var`).
//!
//! Each task owns a [`TaskSuspectList`]. Non-final local releases of
//! `CAN_CYCLE` objects mark them `CycleColor::Purple` and buffer them in O(1)
//! without modifying reference counts or running user code.
//!
//! During a sweep (`collect_once`):
//! 1. **Gray**: trial-decrement internal strong edges in scratch space (real
//!    `ObjHeader.count` values are untouched), stopping at `Shared` objects and
//!    acyclic `Drop`-bearing resources (`has_drop && !reaches_cycle`).
//! 2. **Black**: any gray node with a positive residual scratch count is an
//!    external root; mark it and all locally reachable gray nodes `Black`.
//! 3. **White**: reserve one teardown reference to every unreachable
//!    allocation and invalidate all weak links to the dead group.
//! 4. **Teardown**: outside the sweep, release fields while every member
//!    remains pinned. Acyclic resources can run Drop here. Free raw storage
//!    only after the entire group has released its fields.

#[cfg(kani)]
use crate::kani_proofs::bounded::{Entry, Map as HashMap};
#[cfg(not(kani))]
use std::collections::{HashMap, hash_map::Entry};
use std::sync::atomic::Ordering;

use finch_abi::{CycleColor, ObjHeader};

use super::retire::{Retired, release_group, retire};

/// Pure kernel: marks a live `Local` header `Purple` and sets `buffered = true`
/// if not already buffered, returning `true` iff the caller must insert `obj`
/// into its suspect list. Never buffers null, `Shared`, or `Dead` headers.
///
/// # Safety
/// If `obj` is non-null, it must point to a valid, live `ObjHeader`.
// KANI: proof_arc_cycle_collector_transitions_and_traversability
pub(crate) unsafe fn suspect_mark_purple_if_local(obj: *mut ObjHeader) -> bool {
    if obj.is_null() {
        return false;
    }
    // SAFETY: Caller guarantees `obj` is live.
    // KANI: proof_arc_cycle_collector_transitions_and_traversability
    let hdr = unsafe { &*obj };
    if hdr.count.load(Ordering::Relaxed) <= 0 {
        return false;
    }
    let already_buffered = hdr.is_buffered();
    hdr.set_color_and_buffered(CycleColor::Purple, true);
    !already_buffered
}

/// Pure kernel: clears `buffered = false` and resets `Purple -> Black` on an
/// unlinked header.
///
/// # Safety
/// If `obj` is non-null, its `ObjHeader` must be valid and readable/writable.
// KANI: proof_arc_cycle_collector_transitions_and_traversability
pub(crate) unsafe fn suspect_clear_unlinked_header(obj: *mut ObjHeader) {
    if obj.is_null() {
        return;
    }
    // SAFETY: Caller guarantees `obj` header is still valid.
    // KANI: proof_arc_cycle_collector_transitions_and_traversability
    let hdr = unsafe { &*obj };
    let next_color = match hdr.cycle_color() {
        CycleColor::Purple => CycleColor::Black,
        other => other,
    };
    hdr.set_color_and_buffered(next_color, false);
}

/// Mark an unreachable local node white and return the number of internal
/// claims to preserve during teardown. A live node retains its count.
///
/// # Safety
/// `obj` belongs to the exclusively owned gray graph after black propagation.
// KANI: proof_arc_cycle_collector_transitions_and_traversability
pub(crate) unsafe fn suspect_classify_white_header(obj: *mut ObjHeader) -> Option<usize> {
    // SAFETY: The collector owns the live header throughout classification.
    // KANI: proof_arc_cycle_collector_transitions_and_traversability
    let hdr = unsafe { &*obj };
    let count = hdr.count.load(Ordering::Relaxed);
    if count <= 0 || hdr.cycle_color() == CycleColor::Black {
        return None;
    }
    hdr.set_color_and_buffered(CycleColor::White, false);
    Some(count as usize)
}

/// Default suspect buffer threshold suggesting a safe-point collection sweep
/// (`guide/src/structs-and-classes.md#breaking-reference-cycles-with-weak-var`).
pub const DEFAULT_CYCLE_THRESHOLD: usize = 128;

/// Per-task suspect buffer and trial-deletion cycle collector state.
///
/// Worker-local storage keeps a distinct list for each pinned task.
#[derive(Debug)]
pub struct TaskSuspectList {
    entries: Vec<*mut ObjHeader>,
    index: HashMap<usize, usize>,
    sweeping: bool,
    threshold: usize,
    survivors: usize,
    reclaimed_count: usize,
}

impl Default for TaskSuspectList {
    fn default() -> Self {
        Self::new()
    }
}

impl TaskSuspectList {
    /// Creates an empty suspect list with [`DEFAULT_CYCLE_THRESHOLD`].
    pub fn new() -> Self {
        Self::with_threshold(DEFAULT_CYCLE_THRESHOLD)
    }

    /// Creates an empty suspect list with a custom threshold.
    pub fn with_threshold(threshold: usize) -> Self {
        Self {
            entries: Vec::new(),
            index: HashMap::new(),
            sweeping: false,
            threshold: threshold.max(1),
            survivors: 0,
            reclaimed_count: 0,
        }
    }

    // The symbolic index holds two keys. Reserve their slots before the
    // first insertion so neither removal order has to model reallocation.
    #[cfg(kani)]
    pub(crate) fn reserve_pair(&mut self) {
        self.entries.reserve_exact(2);
    }

    /// Returns the number of currently buffered suspect roots.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns `true` if there are no buffered suspects.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Rewalking a growing live chain after each fixed batch costs quadratic
    /// work. Wait for a quarter of the last live graph in new candidates.
    /// Garbage-heavy passes return to the small batch size. A handoff or
    /// task exit always drains the list regardless of this scheduling hint.
    pub fn should_collect(&self) -> bool {
        self.entries.len() >= self.threshold.max(self.survivors.div_ceil(4))
    }

    /// Returns `true` while a collector sweep is actively executing.
    pub fn is_sweeping(&self) -> bool {
        self.sweeping
    }

    /// Returns the cumulative count of dead cyclic objects reclaimed by this collector.
    pub fn reclaimed_count(&self) -> usize {
        self.reclaimed_count
    }

    /// Returns `true` if `obj` is currently registered in this suspect list.
    pub fn contains(&self, obj: *const ObjHeader) -> bool {
        self.index.contains_key(&obj.addr())
    }

    /// Marks `obj` purple and adds it to the suspect list in O(1) if not already
    /// buffered. Never buffers `Shared` or dead objects.
    ///
    /// # Safety
    /// `obj` must be a valid, live, `Local` `ObjHeader`.
    // KANI: proof_cycle_suspect_membership
    pub unsafe fn record_suspect(&mut self, obj: *mut ObjHeader) {
        if obj.is_null() {
            return;
        }
        // SAFETY: Caller guarantees `obj` is live and local.
        // KANI: proof_cycle_suspect_membership
        if unsafe { suspect_mark_purple_if_local(obj) } {
            let addr = obj.addr();
            let pos = self.entries.len();
            self.entries.push(obj);
            self.index.insert(addr, pos);
        }
    }

    /// Unlinks `obj` from this suspect list in O(1) time (swap-remove) and clears
    /// its `buffered` bit and `Purple` color.
    ///
    /// # Safety
    /// If `obj` is non-null, its header must still be live storage and any
    /// existing registration must belong to this list.
    // KANI: proof_cycle_suspect_membership
    pub unsafe fn unlink(&mut self, obj: *mut ObjHeader) {
        if obj.is_null() {
            return;
        }
        remove_suspect(&mut self.entries, &mut self.index, obj.addr());
        // SAFETY: Caller guarantees `obj` header is still valid.
        // KANI: proof_cycle_suspect_membership
        unsafe {
            suspect_clear_unlinked_header(obj);
        }
    }

    /// Runs a single Bacon–Rajan trial-deletion sweep over the currently buffered
    /// suspects, then drains outgoing pending releases *after* exiting the sweep.
    ///
    /// Returns the number of dead cyclic objects reclaimed during this pass.
    ///
    /// # Safety
    /// All buffered objects belong to this task. They and their local
    /// descendants are live, fully initialized and exclusively owned. Each
    /// visitor reports every strong claim once, including repeated fields.
    /// Each fixed-size field destructor consumes exactly those claims.
    // KANI: proof_cycle_flush_survivor
    pub unsafe fn collect_once(&mut self) -> usize {
        if self.sweeping {
            return 0;
        }
        if self.entries.is_empty() {
            return 0;
        }

        // SAFETY: Forwarded from caller contract.
        // KANI: proof_cycle_flush_survivor
        let retired = unsafe { self.sweep() };
        let reclaimed = retired.len();
        // SAFETY: The entire unreachable group is now pinned and weak links
        // are invalid. No field destructor runs during the sweep.
        // KANI: proof_cycle_flush_survivor
        unsafe { release_group(retired) };
        reclaimed
    }

    /// Repeatedly sweeps suspects and drains pending releases until both are
    /// completely empty (`guide/src/stdlib/prelude.md#scoped`).
    ///
    /// Returns the total number of cyclic objects reclaimed across all passes.
    ///
    /// # Safety
    /// Same exclusive task-local preconditions as [`Self::collect_once`].
    // KANI: proof_cycle_flush_survivor
    pub unsafe fn flush_all(&mut self) -> usize {
        let mut total = 0usize;
        while !self.entries.is_empty() {
            // SAFETY: Forwarded from caller contract.
            // KANI: proof_cycle_flush_survivor
            let reclaimed = unsafe { self.collect_once() };
            total += reclaimed;
            // Safety guard: surviving candidates are never requeued, so if a
            // pass didn't empty the list something is sweeping reentrantly.
            if self.sweeping {
                break;
            }
        }
        total
    }
}

/// Repair the moved entry's position after swap removal. This operation
/// only compares addresses. It never reads a candidate header.
pub(crate) fn remove_suspect(
    entries: &mut Vec<*mut ObjHeader>,
    index: &mut HashMap<usize, usize>,
    addr: usize,
) {
    let Some(pos) = index.remove(&addr) else {
        return;
    };
    debug_assert!(pos < entries.len());
    // After the pop, the length is the old position of the last entry.
    // Only an earlier removal leaves a gap. Its replacement is already
    // indexed, so update that position in place.
    if let Some(last) = entries.pop()
        && pos != entries.len()
    {
        entries[pos] = last;
        let moved = index.get_mut(&last.addr());
        debug_assert_eq!(moved.as_deref(), Some(&entries.len()));
        if let Some(slot) = moved {
            *slot = pos;
        }
    }
}

#[cfg(not(kani))]
#[test]
fn suspect_positions_follow_repeated_removals() {
    // Only addresses are used. The symbolic map holds two keys, so exercise
    // moves into a nonzero slot and repeated moves with the native map.
    let mut expected = vec![8, 16, 24, 32];
    let mut entries = expected
        .iter()
        .copied()
        .map(std::ptr::without_provenance_mut)
        .collect();
    let mut index = expected
        .iter()
        .copied()
        .enumerate()
        .map(|(i, addr)| (addr, i))
        .collect();
    for addr in [16, 16, 8, 32, 24, 24] {
        if let Some(pos) = expected.iter().position(|&key| key == addr) {
            expected.swap_remove(pos);
        }
        remove_suspect(&mut entries, &mut index, addr);
        assert_eq!(entries.len(), expected.len());
        assert_eq!(index.len(), expected.len());
        for (pos, &key) in expected.iter().enumerate() {
            assert_eq!(entries[pos].addr(), key);
            assert_eq!(index.get(&key), Some(&pos));
        }
    }
}

/// Returns `true` iff `obj` should participate in local trial deletion rather
/// than acting as an outgoing edge boundary.
///
/// Stops at `Shared` objects (`count < 0`), dead objects (`count == 0`), and
/// acyclic `Drop`-bearing resources (`has_drop && !reaches_cycle`) per
/// `guide/src/structs-and-classes.md#deterministic-final-cleanup-with-drop`.
///
/// # Safety
/// `obj` must be a valid non-null `ObjHeader` pointer.
// KANI: proof_arc_cycle_collector_transitions_and_traversability
pub(crate) unsafe fn is_traversable_gray_node(obj: *mut ObjHeader) -> bool {
    // SAFETY: Caller guarantees `obj` is valid and non-null.
    // KANI: proof_arc_cycle_collector_transitions_and_traversability
    let hdr = unsafe { &*obj };
    if hdr.count.load(Ordering::Acquire) <= 0 {
        return false;
    }
    // SAFETY: `obj` carries a valid `'static` `TypeDesc`.
    // KANI: proof_arc_cycle_collector_transitions_and_traversability
    let desc = unsafe { hdr.desc() };
    if desc.flags.has_drop() && !desc.flags.reaches_cycle() {
        return false;
    }
    true
}

/// Used only as the visitor callback with a collector-owned edge vector.
/// The visitor must call back synchronously and preserve the context pointer.
pub(crate) extern "C" fn collect_child_edge(child: *mut ObjHeader, ctx: *mut u8) {
    if child.is_null() {
        return;
    }
    // SAFETY: Collection and publication both lend a live vector of child
    // pointers for the duration of this synchronous visit.
    // KANI: proof_cycle_trace
    let edges = unsafe { &mut *ctx.cast::<Vec<*mut ObjHeader>>() };
    edges.push(child);
}

mod current;
mod trial;
pub(crate) use current::{
    before_join, collect_if_due, finish_task, record_suspect_current, try_unlink_suspect_current,
    unlink_suspect_current,
};
pub use current::{
    collect_cycles_current, flush_suspects_current, is_sweeping_current, suspect_count_current,
    with_current_suspects,
};
pub(crate) use trial::Trial;

impl TaskSuspectList {
    /// Retire unreachable nodes as one group without running user code.
    ///
    /// # Safety
    /// Same exclusive task-local preconditions as [`Self::collect_once`].
    // KANI: proof_cycle_flush_survivor
    unsafe fn sweep(&mut self) -> Vec<Retired> {
        self.sweeping = true;
        let roots = core::mem::take(&mut self.entries);
        self.index.clear();

        let mut purple_roots: Vec<*mut ObjHeader> = Vec::with_capacity(roots.len());
        for root in roots {
            if root.is_null() {
                continue;
            }
            // SAFETY: Every buffered suspect is live until unlinked.
            // KANI: proof_cycle_flush_survivor
            let hdr = unsafe { &*root };
            hdr.set_buffered(false);
            if hdr.count.load(Ordering::Acquire) > 0 && hdr.cycle_color() == CycleColor::Purple {
                purple_roots.push(root);
            }
        }

        let mut retired = Vec::new();
        if !purple_roots.is_empty() {
            // SAFETY: This task owns the roots and every traversable child.
            // All counts and fields stay stable until all white nodes are pinned.
            // KANI: proof_cycle_purple_pass
            unsafe {
                let trial = Trial::trace(purple_roots);
                trial.mark_reachable();
                let visited = trial.counts.len();
                retired = trial.retire_unreachable();
                self.survivors = visited - retired.len();
            }
            self.reclaimed_count += retired.len();
        }
        self.sweeping = false;
        retired
    }
}

/// C ABI entry point running a single trial-deletion cycle collection sweep on
/// either the explicitly provided `suspects` list or (when null) the current
/// task's default suspect list.
///
/// Returns the number of cyclic objects reclaimed.
///
/// # Safety
/// If `suspects` is non-null, it must point to an exclusively owned
/// [`TaskSuspectList`] belonging to the current task.
// KANI: proof_cycle_dispatch
pub unsafe extern "C" fn rt_collect_cycles(suspects: *mut TaskSuspectList) -> usize {
    if suspects.is_null() {
        // SAFETY: Current thread has exclusive access to its task-local suspects.
        // KANI: proof_cycle_dispatch
        (unsafe { collect_cycles_current() }) + super::actors::collect()
    } else {
        // SAFETY: Caller guarantees exclusive access to `*suspects`.
        // KANI: proof_cycle_dispatch
        unsafe { (*suspects).collect_once() }
    }
}

/// C ABI entry point draining all suspects and pending outgoing releases until
/// empty (used before cross-task publication / transfer, `guide/src/stdlib/prelude.md#scoped`).
///
/// Returns the total number of cyclic objects reclaimed.
///
/// # Safety
/// If `suspects` is non-null, it must point to an exclusively owned
/// [`TaskSuspectList`] belonging to the current task.
#[unsafe(no_mangle)]
// KANI: proof_cycle_dispatch
pub unsafe extern "C" fn rt_flush_suspects(suspects: *mut TaskSuspectList) -> usize {
    if suspects.is_null() {
        // SAFETY: Current thread has exclusive access to its task-local suspects.
        // KANI: proof_cycle_dispatch
        (unsafe { flush_suspects_current() }) + super::actors::collect_sometimes()
    } else {
        // SAFETY: Caller guarantees exclusive access to `*suspects`.
        // KANI: proof_cycle_dispatch
        unsafe { (*suspects).flush_all() }
    }
}
