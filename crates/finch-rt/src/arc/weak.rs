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
use crate::sync::actor::registry::shard_of;

// Only model the lock primitive. Both builds keep the same exclusive
// access interval and execute the same target transitions.
#[cfg(kani)]
use crate::kani_proofs::weak::StateLock;
#[cfg(not(kani))]
use std::sync::Mutex as StateLock;

const NUM_SHARDS: usize = 64;

/// Statistics for one process-wide registry. The first two counters
/// also let the release and collection paths skip an empty table.
/// Use a single backing allocation as for ARC telemetry. With Kani 0.68
/// on arm64 macOS separate zero-valued atomic statics can share storage
/// with the zero in an empty Vec in the verification model.
struct WeakCounts {
    targets: AtomicUsize,
    actors: AtomicUsize,
    blocks: AtomicUsize,
}

static COUNTS: WeakCounts = WeakCounts {
    targets: AtomicUsize::new(0),
    actors: AtomicUsize::new(0),
    blocks: AtomicUsize::new(0),
};

/// Returns the number of currently live [`WeakControlBlock`] allocations.
pub fn live_weak_blocks() -> usize {
    COUNTS.blocks.load(Ordering::Acquire)
}

/// The part of the table for a target. The low bits of an address say little:
/// an object that a task captures starts at a multiple of 128.
#[inline]
pub(crate) fn weak_table_shard_index(addr: usize) -> usize {
    shard_of(addr as u64, NUM_SHARDS)
}

// Who else could use a slot? A `weak var` is a stored property of a class. The
// type checker keeps such a class within one task (E0421) and allows no weak
// property in an actor (E0105). The compiler emits each store, load and clear
// in the task that holds the object, and the destroy call after its last
// claim is gone. "Exclusively writable" below rests on these two rules. The
// runtime cannot check them. The control block is different: tasks share it,
// and its own lock protects it.

/// Replaces `*slot` with `new_block` and returns the displaced pointer (or null if `slot` is null).
///
/// # Safety
/// A non-null `slot` holds an initialized pointer. The task that holds the
/// enclosing object calls this, so no other task uses the slot.
// KANI: proof_arc_weak_control_block_state_machine
#[inline]
#[cfg_attr(kani, kani::requires(slot.is_null() || kani::mem::can_dereference(slot)))]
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
#[cfg_attr(kani, kani::modifies(state))]
#[cfg_attr(kani, kani::ensures(|_: &()| state.dead && state.target.is_null()))]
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
#[cfg_attr(kani, kani::requires(state.dead || state.target.is_null() || kani::mem::can_dereference(state.target)))]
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
    /// Count of weak slots referencing this block, plus 1 while the target
    /// object itself is still registered in `WeakTable`.
    weak_refs: AtomicUsize,
    /// Serializes atomic strong-count upgrade against target invalidation.
    state: StateLock<WeakTargetState>,
}

/// What the table knows about a live object, under its address.
pub(crate) struct Registered {
    pub(crate) block: *mut WeakControlBlock,
    pub(crate) target: *mut ObjHeader,
    /// A possible root for the search for unreachable actors.
    pub(crate) actor: bool,
    /// That search may read this actor. Its death has to be reported.
    pub(crate) noted: bool,
}

// SAFETY: Access to the map is synchronized by its shard `Mutex`, and
// `WeakControlBlock` itself uses internal atomic + mutex synchronization. The
// table does not read the target.
// KANI: proof_weak_slot_claims
unsafe impl Send for Registered {}

struct WeakTable {
    shards: Vec<Mutex<HashMap<usize, Registered>>>,
}

impl WeakControlBlock {
    #[cfg(any(kani, feature = "kani-check"))]
    pub(crate) fn claims(&self) -> usize {
        self.weak_refs.load(Ordering::Acquire)
    }

    fn allocate(target: *mut ObjHeader, refs: usize, actor: bool) -> Registered {
        let block = Box::new(Self {
            weak_refs: AtomicUsize::new(refs),
            state: StateLock::new(WeakTargetState {
                target,
                dead: false,
            }),
        });
        COUNTS.blocks.fetch_add(1, Ordering::Relaxed);
        COUNTS.targets.fetch_add(1, Ordering::Release);
        if actor {
            COUNTS.actors.fetch_add(1, Ordering::Release);
        }
        Registered {
            block: Box::into_raw(block),
            target,
            actor,
            noted: false,
        }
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
    fn shard_for(&self, addr: usize) -> &Mutex<HashMap<usize, Registered>> {
        &self.shards[weak_table_shard_index(addr)]
    }
}

static WEAK_TABLE: OnceLock<WeakTable> = OnceLock::new();

#[inline]
fn weak_table() -> &'static WeakTable {
    WEAK_TABLE.get_or_init(WeakTable::new)
}

// A table entry owns one claim. Keep the shard locked throughout the
// callback so the claim cannot disappear before the caller acquires its own.
fn register(
    addr: usize,
    create: impl FnOnce() -> Registered,
    existing: impl FnOnce(*mut WeakControlBlock),
) -> *mut WeakControlBlock {
    use std::collections::hash_map::Entry;
    let mut shard = weak_table()
        .shard_for(addr)
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    match shard.entry(addr) {
        Entry::Occupied(entry) => {
            let ptr = entry.get().block;
            existing(ptr);
            ptr
        }
        Entry::Vacant(entry) => entry.insert(create()).block,
    }
}

// Removing transfers the table's claim. Return without holding the shard.
fn unregister(addr: usize) -> Option<Registered> {
    let mut shard = weak_table()
        .shard_for(addr)
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    shard.remove(&addr)
}

/// Goes through one shard of the table. Returns false if there is none.
fn visit_registered(shard: usize, mut visit: impl FnMut(&mut Registered)) -> bool {
    let Some(shard) = weak_table().shards.get(shard) else {
        return false;
    };
    let mut entries = shard.lock().unwrap_or_else(|e| e.into_inner());
    entries.values_mut().for_each(&mut visit);
    true
}

/// Decrements a [`WeakControlBlock`]'s `weak_refs` count and frees the block
/// when the last reference disappears.
///
/// # Safety
/// `block` must be a valid, non-null pointer to a live `WeakControlBlock` for
/// which the caller owns one `weak_refs` claim.
// KANI: proof_weak_slot_claims
#[cfg_attr(kani, kani::requires(crate::kani_proofs::weak::has_claim(block)))]
unsafe fn release_control_block(block: *mut WeakControlBlock) {
    // SAFETY: Caller guarantees `block` is live and owns one `weak_refs` claim.
    // KANI: proof_weak_slot_claims
    let is_final = unsafe { weak_ref_dec_is_final(&(*block).weak_refs) };
    if is_final {
        let live_prev = COUNTS.blocks.fetch_sub(1, Ordering::Release);
        debug_assert!(live_prev > 0, "LIVE_WEAK_BLOCKS underflow");
        // SAFETY: `prev == 1` with acquire ordering guarantees this thread holds
        // the final reference to `block`, originally created via `Box::into_raw`.
        // KANI: proof_weak_slot_claims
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
/// A non-null `target` must point to a header whose strong count has
/// already reached `0` (or is isolated inside a dead cycle about to be freed).
// KANI: proof_weak_upgrade_order
#[inline]
pub(crate) unsafe fn invalidate_weak_for(target: *mut ObjHeader) {
    // SAFETY: Forward the caller's final release or isolated cycle.
    // KANI: proof_weak_upgrade_order
    unsafe { invalidate_weak_for_inner(target) };
}

/// Keep the contract on the implementation. Other proofs replace the
/// outer registry boundary and must not replace its contract closures.
///
/// # Safety
/// Same as [`invalidate_weak_for`]. The storage stays live until return.
// KANI: proof_weak_upgrade_order
#[inline]
#[cfg_attr(kani, kani::requires(target.is_null() || kani::mem::can_dereference(target)))]
unsafe fn invalidate_weak_for_inner(target: *mut ObjHeader) {
    if target.is_null() || COUNTS.targets.load(Ordering::Acquire) == 0 {
        return;
    }

    if let Some(Registered {
        block,
        actor,
        noted,
        ..
    }) = unregister(target.addr())
    {
        // The search must know before this actor loses its fields.
        if noted {
            super::actors::report_note(target.addr());
        }
        COUNTS.targets.fetch_sub(1, Ordering::Release);
        // Lock ordering: shard lock is already dropped before acquiring `state`.
        {
            // SAFETY: The table entry owned a `weak_refs` claim keeping `block` alive.
            // KANI: proof_weak_upgrade_order
            let mut state = unsafe { (*block).state.lock().unwrap_or_else(|e| e.into_inner()) };
            if actor {
                COUNTS.actors.fetch_sub(1, Ordering::Release);
            }
            weak_state_invalidate(&mut state);
        }
        // SAFETY: Removing `addr` from `WeakTable` transferred the table's
        // `weak_refs` claim to this function; release it now.
        // KANI: proof_weak_upgrade_order
        unsafe {
            release_control_block(block);
        }
    }
}

/// Stores a weak link to `target` into `slot`, releasing any prior weak link in
/// `slot`. Storing a null `target` clears `slot`.
///
/// # Safety
/// - `slot` must be either null (no-op) or a pointer to a `weak var` storage
///   slot (initially null or holding a previous `*mut WeakControlBlock` from
///   `rt_weak_store`). The calling task holds the enclosing object, and the
///   type checker lets no other task reach it (E0421).
/// - If `target` is non-null, the caller must hold a live strong reference to
///   `target` for the duration of this call.
#[unsafe(no_mangle)]
// KANI: proof_weak_slot_claims
#[cfg_attr(kani, kani::requires(crate::kani_proofs::arc::live_or_empty(target)))]
#[cfg_attr(kani, kani::requires(crate::kani_proofs::weak::valid_slot(slot)))]
pub unsafe extern "C" fn rt_weak_store(slot: *mut *mut WeakControlBlock, target: *mut ObjHeader) {
    if slot.is_null() {
        return;
    }
    // SAFETY: A non-null target is held live by the caller. A zero
    // count defensively refuses registration before touching the table.
    // KANI: proof_weak_slot_claims
    if target.is_null() || unsafe { (*target).raw_count_word(Ordering::Acquire) } == 0 {
        // SAFETY: The slot is valid for clearing by the caller's contract.
        // KANI: proof_weak_slot_claims
        unsafe { rt_weak_clear(slot) };
        return;
    }

    let block = register(
        target.addr(),
        // One claim for the table and one for the new slot.
        || WeakControlBlock::allocate(target, 2, false),
        |existing| {
            // SAFETY: The shard lock keeps the table's claim live here.
            // KANI: proof_weak_slot_claims
            let prev = unsafe { (*existing).weak_refs.fetch_add(1, Ordering::Relaxed) };
            if prev >= isize::MAX as usize {
                eprintln!("finch runtime trap: weak reference count overflow");
                std::process::abort();
            }
        },
    );
    // SAFETY: The slot is writable and the registration supplied a fresh claim.
    // KANI: proof_weak_slot_claims
    unsafe { install_claim(slot, block) };
}

/// Transfer the new claim before releasing the previous one. They may
/// refer to the same control block.
///
/// # Safety
/// The slot is initialized and the caller, as the task that holds the
/// enclosing object, is its only user. It owns any displaced claim
/// and receives either null or a separately owned claim.
// KANI: proof_weak_slot_claims
#[cfg_attr(kani, kani::requires(!slot.is_null() && crate::kani_proofs::weak::valid_slot(slot)))]
#[cfg_attr(kani, kani::requires(block.is_null() || crate::kani_proofs::weak::has_claim(block)))]
unsafe fn install_claim(slot: *mut *mut WeakControlBlock, block: *mut WeakControlBlock) {
    // SAFETY: The caller is the only user of the initialized slot.
    // KANI: proof_weak_slot_claims
    let prev = unsafe { weak_slot_replace(slot, block) };
    if !prev.is_null() {
        // SAFETY: The displaced slot claim was transferred here exactly once.
        // KANI: proof_weak_slot_claims
        unsafe { release_control_block(prev) };
    }
}

/// Atomically upgrades a weak slot to an owned strong reference, returning
/// `null` (`nil`) if the slot is empty or the target has been destroyed.
///
/// # Safety
/// `slot` must be either null (returns null) or a valid pointer to a weak slot
/// initialized to null or managed by `rt_weak_store` / `rt_weak_clear`.
/// The calling task holds the enclosing object. The type checker lets no other
/// task reach it (E0421), so nobody overwrites the slot during this call.
#[unsafe(no_mangle)]
// KANI: proof_weak_upgrade_order
#[cfg_attr(kani, kani::requires(crate::kani_proofs::weak::valid_slot(slot)))]
pub unsafe extern "C" fn rt_weak_load(slot: *mut *mut WeakControlBlock) -> *mut ObjHeader {
    if slot.is_null() {
        return core::ptr::null_mut();
    }
    // SAFETY: Caller guarantees `slot` is a valid readable weak slot.
    // KANI: proof_weak_upgrade_order
    let block = unsafe { *slot };
    if block.is_null() {
        return core::ptr::null_mut();
    }

    // Enter the gate before taking the target lock. The collector never waits
    // for this lock while it closes a part of the gate.
    let upgrade = super::actors::retain_guard();
    // SAFETY: Non-null `block` in `slot` is kept alive by the slot's `weak_refs`
    // claim for the duration of this call.
    // KANI: proof_weak_upgrade_order
    let mut state = unsafe { (*block).state.lock().unwrap_or_else(|e| e.into_inner()) };
    // The collector may have declared the target dead without having reached
    // this block yet. Otherwise it learns here that somebody uses the target.
    if !upgrade.may_upgrade(state.target.addr()) {
        return core::ptr::null_mut();
    }
    // SAFETY: Holding `state` prevents `invalidate_weak_for` from completing while upgrading.
    // KANI: proof_weak_upgrade_order
    unsafe { weak_state_try_upgrade(&mut state) }
}

/// Holds the lock that decides between an upgrade and the invalidation.
#[cfg(test)]
pub(crate) unsafe fn hold_target(
    slot: *mut WeakControlBlock,
) -> std::sync::MutexGuard<'static, WeakTargetState> {
    // SAFETY: The caller keeps its weak slot until the guard is gone.
    unsafe { (*slot).state.lock().unwrap() }
}

/// Clears a weak slot to `nil` (null) and releases its control-block claim.
///
/// # Safety
/// A non-null slot is initialized and owns any non-null control-block claim
/// stored in it. The calling task holds the enclosing object, and the type
/// checker lets no other task reach it (E0421).
#[unsafe(no_mangle)]
// KANI: proof_weak_slot_claims
#[cfg_attr(kani, kani::requires(crate::kani_proofs::weak::valid_slot(slot)))]
pub unsafe extern "C" fn rt_weak_clear(slot: *mut *mut WeakControlBlock) {
    if slot.is_null() {
        return;
    }
    // SAFETY: The caller is the only user of the slot, which owns any prior claim.
    // KANI: proof_weak_slot_claims
    unsafe { install_claim(slot, core::ptr::null_mut()) };
}

/// Releases a weak slot's control-block claim when the enclosing object or slot
/// is torn down (`guide/src/stdlib/intro.md#value-vs-reference-semantics`).
///
/// # Safety
/// A non-null slot is initialized and owns any non-null control-block claim
/// stored in it. The last claim on the enclosing object is gone, or the
/// calling task still holds that object, so nobody else can reach the slot.
#[unsafe(no_mangle)]
// KANI: proof_weak_slot_claims
#[cfg_attr(kani, kani::requires(crate::kani_proofs::weak::valid_slot(slot)))]
pub unsafe extern "C" fn rt_weak_destroy(slot: *mut *mut WeakControlBlock) {
    // SAFETY: Clearing and releasing the slot satisfies teardown semantics and
    // leaves the slot defensively nulled.
    // KANI: proof_weak_slot_claims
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
// KANI: proof_weak_actor_notes
#[cfg_attr(kani, kani::requires(!target.is_null() && crate::kani_proofs::arc::shared_or_empty(target)))]
pub(crate) unsafe fn observe_actor(target: *mut ObjHeader) {
    // SAFETY: The receiver keeps its header and descriptor alive.
    // KANI: proof_weak_actor_notes
    let desc = unsafe { (*target).desc() };
    if !needs_actor_observation(desc) {
        return;
    }
    register(
        target.addr(),
        || WeakControlBlock::allocate(target, 1, true),
        |_| {},
    );
}

pub(crate) fn has_actor_observations() -> bool {
    COUNTS.actors.load(Ordering::Acquire) != 0
}

/// Leaves a note on each registered actor in one shard of the table and
/// returns these actors, or nothing after the last shard. They are not held.
/// One that dies takes its note out of the table and reports it before it
/// loses a field, so the caller must look for reports before it reads any of
/// them.
pub(crate) fn note_some_actors(shard: usize) -> Option<Vec<*mut ObjHeader>> {
    let mut roots = Vec::new();
    visit_registered(shard, |entry| {
        if entry.actor {
            entry.noted = true;
            roots.push(entry.target);
        }
    })
    .then_some(roots)
}

#[cfg(test)]
mod tests {
    use finch_abi::CACHE_LINE_BYTES;

    use super::{NUM_SHARDS, weak_table_shard_index};

    /// No part gets much more than its share, whether the objects are small
    /// or have cache lines of their own.
    #[test]
    fn objects_of_every_size_spread_over_the_table() {
        for size in [32, 48, CACHE_LINE_BYTES, 2 * CACHE_LINE_BYTES] {
            let mut parts = [0; NUM_SHARDS];
            for n in 0..100 * NUM_SHARDS {
                parts[weak_table_shard_index(0x7f00_0000_0000 + n * size)] += 1;
            }
            let most = parts.iter().max();
            assert!(most < Some(&150), "{size}: {parts:?}");
        }
    }
}
