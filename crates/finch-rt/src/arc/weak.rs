//! Weak reference control blocks and atomic upgrade/invalidation (`book/weak.md`).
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
use std::sync::atomic::{AtomicUsize, Ordering, fence};
use std::sync::{Mutex, OnceLock};

use finch_abi::{CycleColor, ObjHeader};

use crate::arc::header::try_inc_nonzero;

const NUM_SHARDS: usize = 64;

/// Number of targets currently registered in `WeakTable` (fast-path skip for
/// objects when no weak targets exist in the process).
static ACTIVE_WEAK_TARGETS: AtomicUsize = AtomicUsize::new(0);

/// Telemetry count of currently live `WeakControlBlock` allocations.
static LIVE_WEAK_BLOCKS: AtomicUsize = AtomicUsize::new(0);

/// Returns the number of currently live [`WeakControlBlock`] allocations.
pub fn live_weak_blocks() -> usize {
    LIVE_WEAK_BLOCKS.load(Ordering::Acquire)
}

/// Internal target pointer & liveness protected by a mutex so upgrade and
/// invalidation are strictly serialized without use-after-free.
struct WeakTargetState {
    target: *mut ObjHeader,
    dead: bool,
}

// SAFETY: `WeakTargetState` is only accessed while holding `WeakControlBlock::state`.
// The target pointer is cleared and `dead` is set to `true` before the target's
// `Drop` hook or deallocation runs.
unsafe impl Send for WeakTargetState {}

/// Lazily allocated side control block backing one target object's weak links.
pub struct WeakControlBlock {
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
unsafe impl Send for SendBlockPtr {}

struct WeakTable {
    shards: Vec<Mutex<HashMap<usize, SendBlockPtr>>>,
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
        // Mix high bits down so 16-byte-aligned heap addresses spread evenly.
        let mixed = (addr >> 4).wrapping_mul(0x9E37_79B9_7F4A_7C15_u64 as usize);
        &self.shards[mixed & (NUM_SHARDS - 1)]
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
unsafe fn release_control_block(block: *mut WeakControlBlock) {
    // SAFETY: Caller guarantees `block` is live and owns one `weak_refs` claim.
    let prev = unsafe { (*block).weak_refs.fetch_sub(1, Ordering::Release) };
    debug_assert!(prev > 0, "WeakControlBlock weak_refs underflow");
    if prev == 1 {
        fence(Ordering::Acquire);
        let live_prev = LIVE_WEAK_BLOCKS.fetch_sub(1, Ordering::Release);
        debug_assert!(live_prev > 0, "LIVE_WEAK_BLOCKS underflow");
        // SAFETY: `prev == 1` with Acquire fence guarantees this thread holds
        // the final reference to `block`, originally created via `Box::into_raw`.
        unsafe {
            drop(Box::from_raw(block));
        }
    }
}

/// Permanently invalidates any [`WeakControlBlock`] registered for `target`.
///
/// Called on final strong release **before** `Drop.drop` runs, and for every
/// member of a dead cycle **before** any member is freed (`book/weak.md`).
///
/// # Safety
/// `target` must be a non-null `ObjHeader` pointer whose strong count has
/// already reached `0` (or is isolated inside a dead cycle about to be freed).
pub(crate) unsafe fn invalidate_weak_for(target: *mut ObjHeader) {
    if target.is_null() || ACTIVE_WEAK_TARGETS.load(Ordering::Acquire) == 0 {
        return;
    }

    let addr = target as usize;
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
            let mut state = unsafe { (*block).state.lock().unwrap_or_else(|e| e.into_inner()) };
            state.dead = true;
            state.target = core::ptr::null_mut();
        }
        // SAFETY: Removing `addr` from `WeakTable` transferred the table's
        // `weak_refs` claim to this function; release it now.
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
pub unsafe extern "C" fn rt_weak_store(slot: *mut *mut WeakControlBlock, target: *mut ObjHeader) {
    if slot.is_null() {
        return;
    }
    if target.is_null() {
        // SAFETY: `slot` is non-null and valid per caller contract.
        unsafe { rt_weak_clear(slot) };
        return;
    }

    // Refuse to create a weak link to an already-dead target.
    // SAFETY: Caller holds a live strong reference to `target` (or if misused
    // on a dead header, reading its atomic count avoids creating a live link).
    if unsafe { (*target).raw_count_word(Ordering::Acquire) } == 0 {
        // SAFETY: `slot` is valid per caller contract.
        unsafe { rt_weak_clear(slot) };
        return;
    }

    let addr = target as usize;
    let block = {
        let mut guard = weak_table()
            .shard_for(addr)
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(&SendBlockPtr(existing)) = guard.get(&addr) {
            // SAFETY: `existing` is kept alive by the table's `weak_refs` claim
            // while we hold the shard lock.
            let prev = unsafe { (*existing).weak_refs.fetch_add(1, Ordering::Relaxed) };
            if prev >= isize::MAX as usize {
                eprintln!("finch runtime trap: weak reference count overflow");
                std::process::abort();
            }
            existing
        } else {
            // Initial weak_refs = 2: 1 for WeakTable, 1 for this weak slot.
            let boxed = Box::new(WeakControlBlock {
                weak_refs: AtomicUsize::new(2),
                state: Mutex::new(WeakTargetState {
                    target,
                    dead: false,
                }),
            });
            let raw = Box::into_raw(boxed);
            LIVE_WEAK_BLOCKS.fetch_add(1, Ordering::Relaxed);
            ACTIVE_WEAK_TARGETS.fetch_add(1, Ordering::Release);
            guard.insert(addr, SendBlockPtr(raw));
            raw
        }
    };

    // Replace the slot first, then release the displaced control block.
    // SAFETY: Caller guarantees `slot` is a valid aligned pointer to a weak slot.
    let prev = unsafe {
        let old = *slot;
        *slot = block;
        old
    };
    if !prev.is_null() {
        // SAFETY: `prev` was an owned control-block claim stored in `slot`.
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
pub unsafe extern "C" fn rt_weak_load(slot: *mut *mut WeakControlBlock) -> *mut ObjHeader {
    if slot.is_null() {
        return core::ptr::null_mut();
    }
    // SAFETY: Caller guarantees `slot` is a valid readable weak slot.
    let block = unsafe { *slot };
    if block.is_null() {
        return core::ptr::null_mut();
    }

    // SAFETY: Non-null `block` in `slot` is kept alive by the slot's `weak_refs`
    // claim for the duration of this call.
    let mut state = unsafe { (*block).state.lock().unwrap_or_else(|e| e.into_inner()) };
    if state.dead || state.target.is_null() {
        return core::ptr::null_mut();
    }

    let target = state.target;
    // SAFETY: While holding `state`, `invalidate_weak_for(target)` cannot
    // complete and therefore `target` has not run `Drop` or been freed.
    match unsafe { try_inc_nonzero(target) } {
        Some(new_word) => {
            if new_word > 0 {
                // Local retain clears Purple color just like `rt_rc_inc`.
                // SAFETY: `target` is live and local.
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
            state.dead = true;
            state.target = core::ptr::null_mut();
            core::ptr::null_mut()
        }
    }
}

/// Clears a weak slot to `nil` (null) and releases its control-block claim.
///
/// # Safety
/// `slot` must be either null (no-op) or a valid writable pointer to a weak slot.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_weak_clear(slot: *mut *mut WeakControlBlock) {
    if slot.is_null() {
        return;
    }
    // SAFETY: Caller guarantees `slot` is valid and writable.
    let prev = unsafe {
        let old = *slot;
        *slot = core::ptr::null_mut();
        old
    };
    if !prev.is_null() {
        // SAFETY: `prev` was an owned control-block claim stored in `slot`.
        unsafe {
            release_control_block(prev);
        }
    }
}

/// Releases a weak slot's control-block claim when the enclosing object or slot
/// is torn down (`book/memory.md`).
///
/// # Safety
/// `slot` must be either null (no-op) or a valid writable pointer to a weak slot.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_weak_destroy(slot: *mut *mut WeakControlBlock) {
    // SAFETY: Clearing and releasing the slot satisfies teardown semantics and
    // leaves the slot defensively nulled.
    unsafe {
        rt_weak_clear(slot);
    }
}
