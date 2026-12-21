//! Weak reference control blocks and atomic upgrade/invalidation (`guide/src/structs-and-classes.md#breaking-reference-cycles-with-weak-var`).
//!
//! Each live target object that has ever had a weak reference stored against it
//! lazily receives a heap-allocated [`WeakControlBlock`] recorded in a sharded
//! side table (`WeakTable`). The control block survives until both:
//! 1. the target object's final release (or cycle-collector invalidation) removes
//!    it from the side table and marks the target permanently dead, and
//! 2. every weak slot referencing the control block has been cleared or destroyed.
//!
//! Because `rt_weak_load` holds the control block's target-state mutex while
//! atomically upgrading the target's non-zero strong count—and final release
//! must acquire that same mutex to invalidate the target *before* running
//! `Drop.drop` or freeing storage—upgrade vs. destruction is indivisible and
//! recycled object addresses can never revive an expired weak slot.

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};

use finch_abi::{CycleColor, ObjHeader};

use crate::arc::header::try_inc_nonzero;

const NUM_SHARDS: usize = 64;

/// Number of targets currently registered in `WeakTable` (fast-path skip for
/// objects when no weak targets exist in the process).
static ACTIVE_WEAK_TARGETS: AtomicUsize = AtomicUsize::new(0);

/// A non-owning observation of a potentially cyclic actor uses the same
/// lifetime handshake as a weak slot. No source-level weak actor is exposed.
static ACTOR_OBSERVATIONS: AtomicUsize = AtomicUsize::new(0);

/// Telemetry count of currently live `WeakControlBlock` allocations.
static LIVE_WEAK_BLOCKS: AtomicUsize = AtomicUsize::new(0);

/// Returns the number of currently live [`WeakControlBlock`] allocations.
pub fn live_weak_blocks() -> usize {
    LIVE_WEAK_BLOCKS.load(Ordering::Acquire)
}

/// Computes the shard index in `0..NUM_SHARDS` for a target heap address.
#[inline]
pub(crate) const fn weak_table_shard_index(addr: usize) -> usize {
    let mixed = (addr >> 4).wrapping_mul(0x9E37_79B9_7F4A_7C15_u64 as usize);
    mixed & (NUM_SHARDS - 1)
}

/// Replaces `*slot` with `new_block` and returns the displaced pointer (or null if `slot` is null).
///
/// # Safety
/// If `slot` is non-null, it must be valid and writable for a `*mut WeakControlBlock`.
// KANI: proof_arc_weak_control_block_state_machine
#[inline]
pub(crate) unsafe fn weak_slot_replace(
    slot: *mut *mut WeakControlBlock,
    new_block: *mut WeakControlBlock,
) -> *mut WeakControlBlock {
    if slot.is_null() {
        return core::ptr::null_mut();
    }
    // SAFETY: Caller guarantees non-null `slot` is aligned, readable, and writable.
    // KANI: proof_arc_weak_control_block_state_machine
    unsafe {
        let old = *slot;
        *slot = new_block;
        old
    }
}

/// Internal target pointer & liveness protected by a mutex so upgrade and
/// invalidation are strictly serialized without use-after-free.
pub(crate) struct WeakTargetState {
    pub(crate) target: *mut ObjHeader,
    pub(crate) dead: bool,
}

/// Permanently marks a `WeakTargetState` dead and clears its target pointer.
#[inline]
pub(crate) fn weak_state_invalidate(state: &mut WeakTargetState) {
    state.dead = true;
    state.target = core::ptr::null_mut();
}

/// Decrements a weak control block's `weak_refs` counter and returns `true` iff
/// the caller released the final reference (`1 -> 0`) and must deallocate it.
#[inline]
pub(crate) fn weak_ref_dec_is_final(weak_refs: &AtomicUsize) -> bool {
    let prev = weak_refs.fetch_sub(1, Ordering::Release);
    debug_assert!(prev > 0, "WeakControlBlock weak_refs underflow");
    if prev == 1 {
        acquire_final_release!(weak_refs);
    }
    prev == 1
}

/// Pure lock-free state-transition kernel for upgrading a `WeakTargetState`
/// while holding its protecting mutex.
///
/// # Safety
/// While this runs, `state` must be exclusively locked so `state.target` cannot
/// run `Drop` or be deallocated concurrently if `!state.dead`.
// KANI: proof_arc_weak_control_block_state_machine
pub(crate) unsafe fn weak_state_try_upgrade(state: &mut WeakTargetState) -> *mut ObjHeader {
    if state.dead || state.target.is_null() {
        return core::ptr::null_mut();
    }

    let target = state.target;
    // SAFETY: Caller holds exclusive access to `state`, so `target` cannot be freed
    // concurrently before `invalidate_weak_for` acquires the same lock.
    // KANI: proof_arc_weak_control_block_state_machine
    match unsafe { try_inc_nonzero(target) } {
        Some(new_word) => {
            if new_word > 0 {
                // Local retain clears Purple color just like `rt_rc_inc`.
                // SAFETY: `target` is live and local.
                // KANI: proof_arc_weak_control_block_state_machine
                let hdr = unsafe { &*target };
                if hdr.cycle_color() == CycleColor::Purple {
                    hdr.set_cycle_color(CycleColor::Black);
                }
            }
            target
        }
        None => {
            // The target's strong count already reached 0 on a concurrent
            // final release waiting to acquire `state`. Mark dead now.
            weak_state_invalidate(state);
            core::ptr::null_mut()
        }
    }
}

// SAFETY: `WeakTargetState` is only accessed while holding `WeakControlBlock::state`.
// The target pointer is cleared and `dead` is set to `true` before the target's
// `Drop` hook or deallocation runs.
// KANI: proof_arc_weak_control_block_state_machine
unsafe impl Send for WeakTargetState {}

/// Lazily allocated side control block backing one target object's weak links.
pub struct WeakControlBlock {
    /// Internal collector registration. Kept separate from language weak slots.
    actor: bool,
    /// Count of weak slots referencing this block, plus 1 while the target
    /// object itself is still registered in `WeakTable`.
    weak_refs: AtomicUsize,
    /// Serializes atomic strong-count upgrade against target invalidation.
    state: Mutex<WeakTargetState>,
}

/// Pointer wrapper allowing `*mut WeakControlBlock` to live in a `Mutex`-guarded map.
#[derive(Clone, Copy)]
struct SendBlockPtr(*mut WeakControlBlock);

// SAFETY: Access to the map is synchronized by its shard `Mutex`, and
// `WeakControlBlock` itself uses internal atomic + mutex synchronization.
// KANI: proof_arc_weak_control_block_state_machine
unsafe impl Send for SendBlockPtr {}

struct WeakTable {
    shards: Vec<Mutex<HashMap<usize, SendBlockPtr>>>,
}

impl WeakControlBlock {
    fn allocate(target: *mut ObjHeader, refs: usize, actor: bool) -> *mut Self {
        let block = Box::new(Self {
            actor,
            weak_refs: AtomicUsize::new(refs),
            state: Mutex::new(WeakTargetState {
                target,
                dead: false,
            }),
        });
        LIVE_WEAK_BLOCKS.fetch_add(1, Ordering::Relaxed);
        ACTIVE_WEAK_TARGETS.fetch_add(1, Ordering::Release);
        if actor {
            ACTOR_OBSERVATIONS.fetch_add(1, Ordering::Release);
        }
        Box::into_raw(block)
    }
}

impl WeakTable {
    fn new() -> Self {
        let mut shards = Vec::with_capacity(NUM_SHARDS);
        for _ in 0..NUM_SHARDS {
            shards.push(Mutex::new(HashMap::new()));
        }
        Self { shards }
    }

    #[inline]
    fn shard_for(&self, addr: usize) -> &Mutex<HashMap<usize, SendBlockPtr>> {
        &self.shards[weak_table_shard_index(addr)]
    }
}

static WEAK_TABLE: OnceLock<WeakTable> = OnceLock::new();

#[inline]
fn weak_table() -> &'static WeakTable {
    WEAK_TABLE.get_or_init(WeakTable::new)
}

/// Decrements a [`WeakControlBlock`]'s `weak_refs` count and frees the block
/// when the last reference disappears.
///
/// # Safety
/// `block` must be a valid, non-null pointer to a live `WeakControlBlock` for
/// which the caller owns one `weak_refs` claim.
// KANI: proof_arc_weak_control_block_state_machine
unsafe fn release_control_block(block: *mut WeakControlBlock) {
    // SAFETY: Caller guarantees `block` is live and owns one `weak_refs` claim.
    // KANI: proof_arc_weak_control_block_state_machine
    let is_final = unsafe { weak_ref_dec_is_final(&(*block).weak_refs) };
    if is_final {
        let live_prev = LIVE_WEAK_BLOCKS.fetch_sub(1, Ordering::Release);
        debug_assert!(live_prev > 0, "LIVE_WEAK_BLOCKS underflow");
        // SAFETY: `prev == 1` with acquire ordering guarantees this thread holds
        // the final reference to `block`, originally created via `Box::into_raw`.
        // KANI: proof_arc_weak_control_block_state_machine
        unsafe {
            drop(Box::from_raw(block));
        }
    }
}

/// Permanently invalidates any [`WeakControlBlock`] registered for `target`.
///
/// Called on final strong release **before** `Drop.drop` runs, and for every
/// member of a dead cycle **before** any member is freed (`guide/src/structs-and-classes.md#breaking-reference-cycles-with-weak-var`).
///
/// # Safety
/// `target` must be a non-null `ObjHeader` pointer whose strong count has
/// already reached `0` (or is isolated inside a dead cycle about to be freed).
// KANI: proof_arc_weak_control_block_state_machine
pub(crate) unsafe fn invalidate_weak_for(target: *mut ObjHeader) {
    if target.is_null() || ACTIVE_WEAK_TARGETS.load(Ordering::Acquire) == 0 {
        return;
    }

    let addr = target.addr();
    let removed = {
        let mut guard = weak_table()
            .shard_for(addr)
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.remove(&addr)
    };

    if let Some(SendBlockPtr(block)) = removed {
        ACTIVE_WEAK_TARGETS.fetch_sub(1, Ordering::Release);
        // Lock ordering: shard lock is already dropped before acquiring `state`.
        {
            // SAFETY: The table entry owned a `weak_refs` claim keeping `block` alive.
            // KANI: proof_arc_weak_control_block_state_machine
            let mut state = unsafe { (*block).state.lock().unwrap_or_else(|e| e.into_inner()) };
            // SAFETY: The shard transferred its live control-block claim here.
            // KANI: proof_arc_weak_control_block_state_machine
            if unsafe { (*block).actor } {
                ACTOR_OBSERVATIONS.fetch_sub(1, Ordering::Release);
            }
            weak_state_invalidate(&mut state);
        }
        // SAFETY: Removing `addr` from `WeakTable` transferred the table's
        // `weak_refs` claim to this function; release it now.
        // KANI: proof_arc_weak_control_block_state_machine
        unsafe {
            release_control_block(block);
        }
    }
}

/// Stores a weak link to `target` into `slot`, releasing any prior weak link in
/// `slot`. Storing a null `target` clears `slot`.
///
/// # Safety
/// - `slot` must be either null (no-op) or a valid, writable pointer to a
///   `weak var` storage slot (initially null or holding a previous
///   `*mut WeakControlBlock` from `rt_weak_store`).
/// - If `target` is non-null, the caller must hold a live strong reference to
///   `target` for the duration of this call.
#[unsafe(no_mangle)]
// KANI: proof_arc_weak_control_block_state_machine
pub unsafe extern "C" fn rt_weak_store(slot: *mut *mut WeakControlBlock, target: *mut ObjHeader) {
    if slot.is_null() {
        return;
    }
    if target.is_null() {
        // SAFETY: `slot` is non-null and valid per caller contract.
        // KANI: proof_arc_weak_control_block_state_machine
        unsafe { rt_weak_clear(slot) };
        return;
    }

    // Refuse to create a weak link to an already-dead target.
    // SAFETY: Caller holds a live strong reference to `target` (or if misused
    // on a dead header, reading its atomic count avoids creating a live link).
    // KANI: proof_arc_weak_control_block_state_machine
    if unsafe { (*target).raw_count_word(Ordering::Acquire) } == 0 {
        // SAFETY: `slot` is valid per caller contract.
        // KANI: proof_arc_weak_control_block_state_machine
        unsafe { rt_weak_clear(slot) };
        return;
    }

    let addr = target.addr();
    let block = {
        let mut guard = weak_table()
            .shard_for(addr)
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(&SendBlockPtr(existing)) = guard.get(&addr) {
            // SAFETY: `existing` is kept alive by the table's `weak_refs` claim
            // while we hold the shard lock.
            // KANI: proof_arc_weak_control_block_state_machine
            let prev = unsafe { (*existing).weak_refs.fetch_add(1, Ordering::Relaxed) };
            if prev >= isize::MAX as usize {
                eprintln!("finch runtime trap: weak reference count overflow");
                std::process::abort();
            }
            existing
        } else {
            // Initial weak_refs = 2: 1 for WeakTable, 1 for this weak slot.
            let raw = WeakControlBlock::allocate(target, 2, false);
            guard.insert(addr, SendBlockPtr(raw));
            raw
        }
    };

    // Replace the slot first, then release the displaced control block.
    // SAFETY: Caller guarantees `slot` is a valid aligned pointer to a weak slot.
    // KANI: proof_arc_weak_control_block_state_machine
    let prev = unsafe { weak_slot_replace(slot, block) };
    if !prev.is_null() {
        // SAFETY: `prev` was an owned control-block claim stored in `slot`.
        // KANI: proof_arc_weak_control_block_state_machine
        unsafe {
            release_control_block(prev);
        }
    }
}

/// Atomically upgrades a weak slot to an owned strong reference, returning
/// `null` (`nil`) if the slot is empty or the target has been destroyed.
///
/// # Safety
/// `slot` must be either null (returns null) or a valid pointer to a weak slot
/// initialized to null or managed by `rt_weak_store` / `rt_weak_clear`.
#[unsafe(no_mangle)]
// KANI: proof_arc_weak_control_block_state_machine
pub unsafe extern "C" fn rt_weak_load(slot: *mut *mut WeakControlBlock) -> *mut ObjHeader {
    if slot.is_null() {
        return core::ptr::null_mut();
    }
    // SAFETY: Caller guarantees `slot` is a valid readable weak slot.
    // KANI: proof_arc_weak_control_block_state_machine
    let block = unsafe { *slot };
    if block.is_null() {
        return core::ptr::null_mut();
    }

    // Order the upgrade before taking the target lock, as retirement
    // invalidates all weak links while holding the exclusive validation gate.
    let _upgrade = super::actors::retain_guard();
    // SAFETY: Non-null `block` in `slot` is kept alive by the slot's `weak_refs`
    // claim for the duration of this call.
    // KANI: proof_arc_weak_control_block_state_machine
    let mut state = unsafe { (*block).state.lock().unwrap_or_else(|e| e.into_inner()) };
    // SAFETY: Holding `state` prevents `invalidate_weak_for` from completing while upgrading.
    // KANI: proof_arc_weak_control_block_state_machine
    unsafe { weak_state_try_upgrade(&mut state) }
}

/// Clears a weak slot to `nil` (null) and releases its control-block claim.
///
/// # Safety
/// `slot` must be either null (no-op) or a valid writable pointer to a weak slot.
#[unsafe(no_mangle)]
// KANI: proof_arc_weak_control_block_state_machine
pub unsafe extern "C" fn rt_weak_clear(slot: *mut *mut WeakControlBlock) {
    if slot.is_null() {
        return;
    }
    // SAFETY: Caller guarantees `slot` is valid and writable.
    // KANI: proof_arc_weak_control_block_state_machine
    let prev = unsafe { weak_slot_replace(slot, core::ptr::null_mut()) };
    if !prev.is_null() {
        // SAFETY: `prev` was an owned control-block claim stored in `slot`.
        // KANI: proof_arc_weak_control_block_state_machine
        unsafe {
            release_control_block(prev);
        }
    }
}

/// Releases a weak slot's control-block claim when the enclosing object or slot
/// is torn down (`guide/src/stdlib/intro.md#value-vs-reference-semantics`).
///
/// # Safety
/// `slot` must be either null (no-op) or a valid writable pointer to a weak slot.
#[unsafe(no_mangle)]
// KANI: proof_arc_weak_control_block_state_machine
pub unsafe extern "C" fn rt_weak_destroy(slot: *mut *mut WeakControlBlock) {
    // SAFETY: Clearing and releasing the slot satisfies teardown semantics and
    // leaves the slot defensively nulled.
    // KANI: proof_arc_weak_control_block_state_machine
    unsafe {
        rt_weak_clear(slot);
    }
}

/// Only a possible member of a cycle needs a global observation. An
/// acyclic actor may own a private ring. Pinning that actor on another
/// worker can postpone its ordinary final release beyond its owner's join.
pub(crate) fn needs_actor_observation(desc: &finch_abi::TypeDesc) -> bool {
    desc.flags.is_actor() && desc.flags.can_cycle() && desc.visit_strong.is_some()
}

/// Register a live actor as a possible cycle root. The table's single weak
/// claim disappears on ordinary final release, even without a collection.
///
/// # Safety
/// target has a live strong receiver claim and an immutable actor descriptor.
// SAFETY: Only the generated actor entry point registers its borrowed receiver.
// KANI: proof_actor_graph_lifetime
pub(crate) unsafe fn observe_actor(target: *mut ObjHeader) {
    // SAFETY: The receiver keeps its header and descriptor alive.
    // KANI: proof_actor_graph_lifetime
    let desc = unsafe { (*target).desc() };
    if !needs_actor_observation(desc) {
        return;
    }
    let addr = target.addr();
    let mut shard = weak_table()
        .shard_for(addr)
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    shard
        .entry(addr)
        .or_insert_with(|| SendBlockPtr(WeakControlBlock::allocate(target, 1, true)));
}

pub(crate) fn has_actor_observations() -> bool {
    ACTOR_OBSERVATIONS.load(Ordering::Acquire) != 0
}

/// Each returned root has one owned strong claim, acquired with the same
/// non-resurrection rule as a weak load. No registry lock survives the scan.
pub(crate) fn pin_observed_actors() -> Vec<*mut ObjHeader> {
    let mut roots = Vec::new();
    for shard in &weak_table().shards {
        let entries = shard.lock().unwrap_or_else(|e| e.into_inner());
        for &SendBlockPtr(ptr) in entries.values() {
            // SAFETY: Holding the shard keeps its control-block claim live.
            // KANI: proof_arc_weak_control_block_state_machine
            let block = unsafe { &*ptr };
            if block.actor {
                let mut state = block.state.lock().unwrap_or_else(|e| e.into_inner());
                // SAFETY: The target lock excludes invalidation and storage reclamation.
                // KANI: proof_arc_weak_control_block_state_machine
                let obj = unsafe { weak_state_try_upgrade(&mut state) };
                if !obj.is_null() {
                    roots.push(obj);
                }
            }
        }
    }
    roots
}
