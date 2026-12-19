//! Per-task Bacon–Rajan trial-deletion cycle collector (`guide/src/structs-and-classes.md#breaking-reference-cycles-with-weak-var`).
//!
//! Each task owns a [`TaskSuspectList`] (embeddable directly in a `Task` struct
//! or accessed via the thread-local default). Non-final local releases of
//! `CAN_CYCLE` objects mark them `CycleColor::Purple` and buffer them in O(1)
//! without modifying reference counts or running user code.
//!
//! During a sweep (`collect_once`):
//! 1. **Gray**: trial-decrement internal strong edges in scratch space (real
//!    `ObjHeader.count` values are untouched), stopping at `Shared` objects and
//!    acyclic `Drop`-bearing resources (`has_drop && !reaches_cycle`).
//! 2. **Black**: any gray node with a positive residual scratch count is an
//!    external root; mark it and all locally reachable gray nodes `Black`.
//! 3. **White**: remaining gray nodes form the dead cycle set. Mark all of them
//!    `White` and dead (`count = 0`), then invalidate **all** weak links to the
//!    entire white set before freeing any member (`guide/src/structs-and-classes.md#breaking-reference-cycles-with-weak-var`).
//! 4. **Sweep**: collect every outgoing edge leaving the white set (including
//!    edges to `Shared` objects, live `Black` nodes, and acyclic `Drop`
//!    resources) into `pending_releases`, free every white node's raw storage,
//!    discard scratch state, and exit the sweeping state.
//! 5. **Post-sweep releases**: release every queued outgoing claim through
//!    ordinary `rt_rc_dec` **after** the sweep has finished, ensuring **zero
//!    user code (`Drop.drop`) ever executes during the collector sweep**
//!    (`guide/src/structs-and-classes.md#deterministic-final-cleanup-with-drop`).

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::Ordering;

use finch_abi::{CycleColor, ObjHeader};

use crate::arc::header::{dealloc_raw_storage_only, rt_rc_dec};
use crate::arc::weak::invalidate_weak_for;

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
    hdr.set_cycle_color(CycleColor::Purple);
    if !hdr.is_buffered() {
        hdr.set_buffered(true);
        true
    } else {
        false
    }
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
    hdr.set_buffered(false);
    if hdr.cycle_color() == CycleColor::Purple {
        hdr.set_cycle_color(CycleColor::Black);
    }
}

/// Pure kernel: classifies a remaining non-Black gray node into the dead `White`
/// cycle set (`color = White`, `count = 0`, `buffered = false`), returning `true`
/// iff the node became white.
///
/// # Safety
/// `obj` must be a valid, non-null `ObjHeader` in the current gray graph.
// KANI: proof_arc_cycle_collector_transitions_and_traversability
pub(crate) unsafe fn suspect_classify_white_header(obj: *mut ObjHeader) -> bool {
    // SAFETY: Caller guarantees `obj` is live in `gray_nodes`.
    // KANI: proof_arc_cycle_collector_transitions_and_traversability
    let hdr = unsafe { &*obj };
    if hdr.cycle_color() != CycleColor::Black {
        hdr.set_cycle_color(CycleColor::White);
        hdr.count.store(0, Ordering::Release);
        hdr.set_buffered(false);
        true
    } else {
        false
    }
}

/// Default suspect buffer threshold suggesting a safe-point collection sweep
/// (`guide/src/structs-and-classes.md#breaking-reference-cycles-with-weak-var`).
pub const DEFAULT_CYCLE_THRESHOLD: usize = 128;

/// Per-task suspect buffer and trial-deletion cycle collector state.
///
/// Embeddable directly inside a scheduler `Task` record so suspects follow the
/// task across worker migrations, or driven via the thread-local default.
#[derive(Debug)]
pub struct TaskSuspectList {
    entries: Vec<*mut ObjHeader>,
    index: HashMap<usize, usize>,
    pending_releases: Vec<*mut ObjHeader>,
    sweeping: bool,
    threshold: usize,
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
            pending_releases: Vec::new(),
            sweeping: false,
            threshold: threshold.max(1),
            reclaimed_count: 0,
        }
    }

    /// Returns the number of currently buffered suspect roots.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns `true` if there are no buffered suspects and no pending releases.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty() && self.pending_releases.is_empty()
    }

    /// Returns `true` if the suspect buffer has reached or exceeded its threshold.
    pub fn should_collect(&self) -> bool {
        self.entries.len() >= self.threshold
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
    // KANI: proof_arc_cycle_collector_transitions_and_traversability
    pub unsafe fn record_suspect(&mut self, obj: *mut ObjHeader) {
        if obj.is_null() {
            return;
        }
        // SAFETY: Caller guarantees `obj` is live and local.
        // KANI: proof_arc_cycle_collector_transitions_and_traversability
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
    /// If `obj` is non-null, its `ObjHeader` must still be readable/writable.
    // KANI: proof_arc_cycle_collector_transitions_and_traversability
    pub unsafe fn unlink(&mut self, obj: *mut ObjHeader) {
        if obj.is_null() {
            return;
        }
        let addr = obj.addr();
        if let Some(pos) = self.index.remove(&addr) {
            self.entries.swap_remove(pos);
            if pos < self.entries.len() {
                let moved_addr = self.entries[pos].addr();
                self.index.insert(moved_addr, pos);
            }
        }
        // SAFETY: Caller guarantees `obj` header is still valid.
        // KANI: proof_arc_cycle_collector_transitions_and_traversability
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
    /// Every buffered pointer in this list must refer to a live, task-local
    /// `ObjHeader` belonging to the currently executing task (exclusive access).
    // KANI: proof_arc_cycle_collector_transitions_and_traversability
    pub unsafe fn collect_once(&mut self) -> usize {
        if self.sweeping {
            return 0;
        }
        if self.entries.is_empty() && self.pending_releases.is_empty() {
            return 0;
        }

        // SAFETY: Forwarded from caller contract.
        // KANI: proof_arc_cycle_collector_transitions_and_traversability
        let (reclaimed, pending) = unsafe { self.sweep_without_post_releases() };

        // Phase 5: execute queued outgoing releases strictly OUTSIDE the sweep.
        // Any `Drop.drop` hooks (e.g. an acyclic resource owned by the dead cycle)
        // execute here with `self.sweeping == false` and clean collector state.
        for target in pending {
            // SAFETY: Each queued target represents one outgoing strong claim
            // previously held by a freed white object.
            unsafe {
                rt_rc_dec(target);
            }
        }

        reclaimed
    }

    /// Repeatedly sweeps suspects and drains pending releases until both are
    /// completely empty (`guide/src/stdlib/prelude.md#scoped`).
    ///
    /// Returns the total number of cyclic objects reclaimed across all passes.
    ///
    /// # Safety
    /// Same exclusive task-local preconditions as [`Self::collect_once`].
    // KANI: proof_arc_cycle_collector_transitions_and_traversability
    pub unsafe fn flush_all(&mut self) -> usize {
        let mut total = 0usize;
        while !self.entries.is_empty() || !self.pending_releases.is_empty() {
            // SAFETY: Forwarded from caller contract.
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

pub(crate) extern "C" fn collect_child_edge(child: *mut ObjHeader, ctx: *mut u8) {
    if child.is_null() {
        return;
    }
    // SAFETY: `ctx` is a valid `&mut Vec<*mut ObjHeader>` passed by `collect_once`.
    // KANI: proof_arc_cycle_collector_transitions_and_traversability
    let edges = unsafe { &mut *ctx.cast::<Vec<*mut ObjHeader>>() };
    edges.push(child);
}

// ---------------------------------------------------------------------------
// Thread-local default suspect list & C ABI entry points
// ---------------------------------------------------------------------------

thread_local! {
    static CURRENT_SUSPECTS: RefCell<TaskSuspectList> = RefCell::new(TaskSuspectList::new());
}

/// Runs `f` with mutable access to the current thread's default [`TaskSuspectList`].
pub fn with_current_suspects<R>(f: impl FnOnce(&mut TaskSuspectList) -> R) -> R {
    CURRENT_SUSPECTS.with(|cell| f(&mut cell.borrow_mut()))
}

/// Returns the number of suspects currently buffered on the current task/thread.
pub fn suspect_count_current() -> usize {
    CURRENT_SUSPECTS.with(|cell| cell.borrow().len())
}

/// Returns `true` if the current thread's cycle collector is currently inside a sweep.
///
/// Useful in `Drop.drop` hooks and tests to assert zero user code runs during sweep!
pub fn is_sweeping_current() -> bool {
    CURRENT_SUSPECTS.with(|cell| {
        cell.try_borrow()
            .map(|list| list.is_sweeping())
            .unwrap_or(true)
    })
}

/// Records `obj` as a purple suspect on the current thread's suspect list.
///
/// # Safety
/// `obj` must be a live, local, potentially cyclic `ObjHeader`.
// KANI: proof_arc_cycle_collector_transitions_and_traversability
pub(crate) unsafe fn record_suspect_current(obj: *mut ObjHeader) {
    CURRENT_SUSPECTS.with(|cell| {
        // SAFETY: Forwarded from caller contract.
        unsafe {
            cell.borrow_mut().record_suspect(obj);
        }
    });
}

/// Unlinks `obj` from the current thread's suspect list if present.
///
/// # Safety
/// `obj` must still have a valid header.
// KANI: proof_arc_cycle_collector_transitions_and_traversability
pub(crate) unsafe fn unlink_suspect_current(obj: *mut ObjHeader) {
    CURRENT_SUSPECTS.with(|cell| {
        if let Ok(mut list) = cell.try_borrow_mut() {
            // SAFETY: Forwarded from caller contract.
            unsafe {
                list.unlink(obj);
            }
        }
    });
}

/// Runs one cycle-collection sweep on the current thread's suspect list.
///
/// Notice that `CURRENT_SUSPECTS` is NOT held borrowed across post-sweep
/// `rt_rc_dec` calls (which may unlink or buffer newly created suspects)!
///
/// # Safety
/// All suspects buffered on the current thread must be live, task-local objects
/// owned exclusively by the current task.
// KANI: proof_arc_cycle_collector_transitions_and_traversability
pub unsafe fn collect_cycles_current() -> usize {
    // Move the suspect list out of the `RefCell` while sweeping/releasing so
    // post-sweep `rt_rc_dec` calls (which may call `record_suspect_current` or
    // `unlink_suspect_current` or query `is_sweeping_current`) never hit a
    // `RefCell` borrow conflict!
    let mut list = CURRENT_SUSPECTS.with(|cell| {
        let mut borrow = cell.borrow_mut();
        if borrow.sweeping {
            return None;
        }
        // Take entries & pending releases while leaving an active sweeping flag
        // inside the RefCell so `is_sweeping_current()` accurately returns `true`
        // during Phases 1-4!
        let taken = TaskSuspectList {
            entries: core::mem::take(&mut borrow.entries),
            index: core::mem::take(&mut borrow.index),
            pending_releases: core::mem::take(&mut borrow.pending_releases),
            sweeping: false,
            threshold: borrow.threshold,
            reclaimed_count: 0,
        };
        borrow.sweeping = true;
        Some(taken)
    });

    let Some(ref mut local) = list else {
        return 0;
    };

    // Run Phases 1–4 inside `collect_phases_1_to_4` with `CURRENT_SUSPECTS.sweeping == true`,
    // then clear `CURRENT_SUSPECTS.sweeping = false` BEFORE running Phase 5 (`rt_rc_dec`)!
    // SAFETY: Caller guarantees exclusive task-local access to buffered suspects.
    // KANI: proof_arc_cycle_collector_transitions_and_traversability
    let (reclaimed, pending) = unsafe { local.sweep_without_post_releases() };

    CURRENT_SUSPECTS.with(|cell| {
        let mut borrow = cell.borrow_mut();
        borrow.sweeping = false;
        borrow.reclaimed_count += reclaimed;
    });

    // Phase 5: run outgoing releases strictly outside the sweep with no RefCell borrow held!
    for target in pending {
        // SAFETY: Each target is one outgoing strong claim from the freed white set.
        unsafe {
            rt_rc_dec(target);
        }
    }

    reclaimed
}

impl TaskSuspectList {
    /// Executes Phases 1–4 of trial deletion (Gray, Black, White, weak invalidation,
    /// white storage free) and returns `(reclaimed_count, pending_outgoing_releases)`
    /// without executing any user code (`rt_rc_dec` / `Drop.drop`).
    ///
    /// # Safety
    /// Same exclusive task-local preconditions as [`Self::collect_once`].
    // KANI: proof_arc_cycle_collector_transitions_and_traversability
    unsafe fn sweep_without_post_releases(&mut self) -> (usize, Vec<*mut ObjHeader>) {
        self.sweeping = true;
        let roots = core::mem::take(&mut self.entries);
        self.index.clear();

        let mut purple_roots: Vec<*mut ObjHeader> = Vec::with_capacity(roots.len());
        for root in roots {
            if root.is_null() {
                continue;
            }
            // SAFETY: Every buffered suspect is live until unlinked.
            // KANI: proof_arc_cycle_collector_transitions_and_traversability
            let hdr = unsafe { &*root };
            hdr.set_buffered(false);
            if hdr.count.load(Ordering::Acquire) > 0 && hdr.cycle_color() == CycleColor::Purple {
                purple_roots.push(root);
            }
        }

        let mut reclaimed_this_pass = 0usize;

        if !purple_roots.is_empty() {
            let mut scratch_rc: HashMap<usize, usize> = HashMap::new();
            let mut gray_nodes: Vec<*mut ObjHeader> = Vec::new();
            let mut edges: HashMap<usize, Vec<*mut ObjHeader>> = HashMap::new();
            let mut work: Vec<*mut ObjHeader> = Vec::new();

            for root in purple_roots {
                // SAFETY: `root` is live and local.
                // KANI: proof_arc_cycle_collector_transitions_and_traversability
                if unsafe { is_traversable_gray_node(root) } {
                    let addr = root.addr();
                    if let std::collections::hash_map::Entry::Vacant(e) = scratch_rc.entry(addr) {
                        // SAFETY: `root` is live and local.
                        let rc = unsafe { (*root).count.load(Ordering::Relaxed) as usize };
                        e.insert(rc);
                        // SAFETY: `root` is live.
                        unsafe { (*root).set_cycle_color(CycleColor::Gray) };
                        gray_nodes.push(root);
                        work.push(root);
                    }
                }
            }

            while let Some(x) = work.pop() {
                let x_addr = x.addr();
                let mut children: Vec<*mut ObjHeader> = Vec::new();
                // SAFETY: `x` carries a valid `'static` `TypeDesc`.
                // KANI: proof_arc_cycle_collector_transitions_and_traversability
                let desc = unsafe { (*x).desc() };
                // SAFETY: `desc.payload_offset` is within `x`.
                let payload = unsafe { x.cast::<u8>().add(desc.payload_offset) };
                if let Some(visit) = desc.visit_strong {
                    visit(
                        payload,
                        collect_child_edge,
                        core::ptr::addr_of_mut!(children).cast::<u8>(),
                    );
                }

                for &child in &children {
                    if child.is_null() {
                        continue;
                    }
                    // SAFETY: `child` is a live strong child of `x`.
                    // KANI: proof_arc_cycle_collector_transitions_and_traversability
                    if !unsafe { is_traversable_gray_node(child) } {
                        continue;
                    }
                    let c_addr = child.addr();
                    if let std::collections::hash_map::Entry::Vacant(e) = scratch_rc.entry(c_addr) {
                        // SAFETY: `child` is live and local.
                        // KANI: proof_arc_cycle_collector_transitions_and_traversability
                        let rc = unsafe { (*child).count.load(Ordering::Relaxed) as usize };
                        e.insert(rc);
                        // SAFETY: `child` is live.
                        unsafe { (*child).set_cycle_color(CycleColor::Gray) };
                        gray_nodes.push(child);
                        work.push(child);
                    }
                    if let Some(rem) = scratch_rc.get_mut(&c_addr) {
                        debug_assert!(
                            *rem > 0,
                            "cycle collector trial-deletion scratch count underflow"
                        );
                        *rem = rem.saturating_sub(1);
                    }
                }

                edges.insert(x_addr, children);
            }

            let mut black_work: Vec<*mut ObjHeader> = Vec::new();
            for &x in &gray_nodes {
                let addr = x.addr();
                if scratch_rc.get(&addr).copied().unwrap_or(0) > 0 {
                    // SAFETY: `x` is live.
                    // KANI: proof_arc_cycle_collector_transitions_and_traversability
                    unsafe { (*x).set_cycle_color(CycleColor::Black) };
                    black_work.push(x);
                }
            }

            while let Some(x) = black_work.pop() {
                let x_addr = x.addr();
                if let Some(children) = edges.get(&x_addr) {
                    for &child in children {
                        let c_addr = child.addr();
                        if scratch_rc.contains_key(&c_addr) {
                            // SAFETY: `child` is live in `gray_nodes`.
                            // KANI: proof_arc_cycle_collector_transitions_and_traversability
                            let c_hdr = unsafe { &*child };
                            if c_hdr.cycle_color() != CycleColor::Black {
                                c_hdr.set_cycle_color(CycleColor::Black);
                                black_work.push(child);
                            }
                        }
                    }
                }
            }

            let mut white_nodes: Vec<*mut ObjHeader> = Vec::new();
            let mut white_set: HashSet<usize> = HashSet::new();
            for &x in &gray_nodes {
                // SAFETY: `x` is live in `gray_nodes`.
                // KANI: proof_arc_cycle_collector_transitions_and_traversability
                if unsafe { suspect_classify_white_header(x) } {
                    white_nodes.push(x);
                    white_set.insert(x.addr());
                }
            }

            for &x in &white_nodes {
                // SAFETY: `x` is dead (`count == 0`) inside the white set.
                // KANI: proof_arc_cycle_collector_transitions_and_traversability
                unsafe {
                    invalidate_weak_for(x);
                }
            }

            for &x in &white_nodes {
                let x_addr = x.addr();
                if let Some(children) = edges.get(&x_addr) {
                    for &child in children {
                        if !child.is_null() && !white_set.contains(&child.addr()) {
                            self.pending_releases.push(child);
                        }
                    }
                }
            }

            reclaimed_this_pass = white_nodes.len();
            self.reclaimed_count += reclaimed_this_pass;

            drop(edges);
            drop(scratch_rc);
            drop(white_set);
            drop(gray_nodes);

            for x in white_nodes {
                // SAFETY: White set storage free after weak invalidation & outgoing capture.
                // KANI: proof_arc_cycle_collector_transitions_and_traversability
                unsafe {
                    dealloc_raw_storage_only(x);
                }
            }
        }

        self.sweeping = false;
        let pending = core::mem::take(&mut self.pending_releases);
        (reclaimed_this_pass, pending)
    }
}

/// Repeatedly collects cycles on the current thread until no suspects or pending
/// releases remain (`guide/src/stdlib/prelude.md#scoped`).
///
/// # Safety
/// Same exclusive task-local preconditions as [`collect_cycles_current`].
// KANI: proof_arc_cycle_collector_transitions_and_traversability
pub unsafe fn flush_suspects_current() -> usize {
    let mut total = 0usize;
    loop {
        let empty = CURRENT_SUSPECTS.with(|cell| cell.borrow().is_empty());
        if empty {
            break;
        }
        // SAFETY: Forwarded from caller contract.
        // KANI: proof_arc_cycle_collector_transitions_and_traversability
        total += unsafe { collect_cycles_current() };
    }
    total
}

/// C ABI entry point running a single trial-deletion cycle collection sweep on
/// either the explicitly provided `suspects` list or (when null) the current
/// thread's default suspect list.
///
/// Returns the number of cyclic objects reclaimed.
///
/// # Safety
/// If `suspects` is non-null, it must point to an exclusively owned
/// [`TaskSuspectList`] belonging to the current task.
#[unsafe(no_mangle)]
// KANI: proof_arc_cycle_collector_transitions_and_traversability
pub unsafe extern "C" fn rt_collect_cycles(suspects: *mut TaskSuspectList) -> usize {
    if suspects.is_null() {
        // SAFETY: Current thread has exclusive access to its task-local suspects.
        (unsafe { collect_cycles_current() }) + super::actors::collect()
    } else {
        // SAFETY: Caller guarantees exclusive access to `*suspects`.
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
// KANI: proof_arc_cycle_collector_transitions_and_traversability
pub unsafe extern "C" fn rt_flush_suspects(suspects: *mut TaskSuspectList) -> usize {
    if suspects.is_null() {
        // SAFETY: Current thread has exclusive access to its task-local suspects.
        (unsafe { flush_suspects_current() }) + super::actors::collect()
    } else {
        // SAFETY: Caller guarantees exclusive access to `*suspects`.
        unsafe { (*suspects).flush_all() }
    }
}
