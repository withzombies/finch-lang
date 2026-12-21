//! ARC allocation, bi-modal Local/Shared reference counting, publication
//! promotion, lazy CoW demotion, and global allocation telemetry
//! (`guide/src/stdlib/intro.md#value-vs-reference-semantics`, `guide/src/stdlib/intro.md#value-vs-reference-semantics`).

use std::alloc::{Layout, alloc_zeroed, dealloc, handle_alloc_error};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};

use finch_abi::{
    BufferHeader, CycleColor, MAX_STRONG_COUNT, OBJ_HEADER_ALIGN, OBJ_HEADER_SIZE, ObjHeader,
    TypeDesc, TypeFlags,
};

use crate::arc::cycles::{record_suspect_current, unlink_suspect_current};
use crate::arc::weak::invalidate_weak_for;
use crate::arc::worklist::destroy_object_iterative;

// ---------------------------------------------------------------------------
// Global Telemetry Counters (for 0-leak & destruction-balance verification)
// ---------------------------------------------------------------------------

// One allocation for all counters. Keeping these together also prevents
// Kani 0.68 from coalescing a zero-initialized atomic with the immutable
// zero capacity of an empty Vec in its generated CBMC program.
struct Telemetry {
    live: AtomicUsize,
    allocations: AtomicUsize,
    deallocations: AtomicUsize,
    drops: AtomicUsize,
    demotions: AtomicUsize,
}

static TELEMETRY: Telemetry = Telemetry {
    live: AtomicUsize::new(0),
    allocations: AtomicUsize::new(0),
    deallocations: AtomicUsize::new(0),
    drops: AtomicUsize::new(0),
    demotions: AtomicUsize::new(0),
};

/// Returns the number of currently live ARC heap allocations (objects + CoW buffers).
pub fn live_allocations() -> usize {
    TELEMETRY.live.load(Ordering::Acquire)
}

/// Returns the cumulative number of ARC heap allocations performed.
pub fn total_allocations() -> usize {
    TELEMETRY.allocations.load(Ordering::Acquire)
}

/// Returns the cumulative number of ARC heap deallocations performed.
pub fn total_deallocations() -> usize {
    TELEMETRY.deallocations.load(Ordering::Acquire)
}

/// Returns the cumulative number of `TypeDesc.drop_hook` executions.
pub fn total_drops() -> usize {
    TELEMETRY.drops.load(Ordering::Acquire)
}

/// Returns the cumulative number of lazy CoW `Shared(1) -> Local(1)` demotions.
pub fn total_demotions() -> usize {
    TELEMETRY.demotions.load(Ordering::Acquire)
}

/// Snapshot of ARC telemetry counters for delta-based assertions in parallel tests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TelemetrySnapshot {
    pub live: usize,
    pub allocs: usize,
    pub deallocs: usize,
    pub drops: usize,
    pub demotions: usize,
}

impl TelemetrySnapshot {
    /// Captures the current telemetry counters.
    pub fn capture() -> Self {
        Self {
            live: live_allocations(),
            allocs: total_allocations(),
            deallocs: total_deallocations(),
            drops: total_drops(),
            demotions: total_demotions(),
        }
    }

    /// Net change in live allocations (`signed`) since this snapshot.
    pub fn delta_live(&self) -> isize {
        live_allocations() as isize - self.live as isize
    }

    /// Number of allocations performed since this snapshot.
    pub fn delta_allocs(&self) -> usize {
        total_allocations().saturating_sub(self.allocs)
    }

    /// Number of deallocations performed since this snapshot.
    pub fn delta_deallocs(&self) -> usize {
        total_deallocations().saturating_sub(self.deallocs)
    }

    /// Number of `Drop` hooks invoked since this snapshot.
    pub fn delta_drops(&self) -> usize {
        total_drops().saturating_sub(self.drops)
    }

    /// Number of lazy CoW demotions performed since this snapshot.
    pub fn delta_demotions(&self) -> usize {
        total_demotions().saturating_sub(self.demotions)
    }
}

#[inline]
pub(crate) fn record_allocation() {
    TELEMETRY.live.fetch_add(1, Ordering::Relaxed);
    TELEMETRY.allocations.fetch_add(1, Ordering::Relaxed);
}

#[inline]
pub(crate) fn record_deallocation() {
    let prev = TELEMETRY.live.fetch_sub(1, Ordering::Release);
    debug_assert!(prev > 0, "LIVE_ALLOCATIONS underflow");
    TELEMETRY.deallocations.fetch_add(1, Ordering::Relaxed);
}

#[inline]
pub(crate) fn record_drop_hook() {
    TELEMETRY.drops.fetch_add(1, Ordering::Relaxed);
}

// ---------------------------------------------------------------------------
// Variable-size storage-only free hooks (used by cycle collector white sweep)
// ---------------------------------------------------------------------------

/// Hook type releasing only the backing allocation of a `VARIABLE_SIZE` buffer
/// without releasing its elements (used during cycle-collector white sweep).
pub type VariableStorageFreeFn = unsafe fn(*mut ObjHeader);

static VAR_FREE_HOOKS: OnceLock<Mutex<HashMap<u64, VariableStorageFreeFn>>> = OnceLock::new();

fn var_free_hooks() -> &'static Mutex<HashMap<u64, VariableStorageFreeFn>> {
    VAR_FREE_HOOKS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Registers a storage-only deallocator for a `VARIABLE_SIZE` `TypeDesc::type_id`.
pub fn register_variable_storage_free_hook(type_id: u64, hook: VariableStorageFreeFn) {
    let mut guard = var_free_hooks().lock().unwrap_or_else(|e| e.into_inner());
    guard.insert(type_id, hook);
}

// ---------------------------------------------------------------------------
// Allocation & Deallocation
// ---------------------------------------------------------------------------

pub(crate) fn fixed_object_layout(desc: &TypeDesc) -> Layout {
    if desc.size < OBJ_HEADER_SIZE {
        eprintln!(
            "finch runtime trap: TypeDesc size ({}) smaller than ObjHeader ({})",
            desc.size, OBJ_HEADER_SIZE
        );
        std::process::abort();
    }
    let align = desc.align.max(OBJ_HEADER_ALIGN);
    match Layout::from_size_align(desc.size, align) {
        Ok(layout) => layout,
        Err(_) => {
            eprintln!(
                "finch runtime trap: invalid TypeDesc layout (size={}, align={})",
                desc.size, desc.align
            );
            std::process::abort();
        }
    }
}

/// Allocates a new zero-initialized Finch heap object in `Local(1)` (`+1`) mode.
///
/// # Safety
/// `desc` must be a valid, non-null, 8-byte-aligned pointer to a `'static`
/// [`TypeDesc`] describing a fixed-size object.
// KANI: proof_arc_bimodal_inc_dec_and_alloc_conservation
pub unsafe fn alloc_obj_local(desc: *const TypeDesc) -> *mut ObjHeader {
    if desc.is_null() {
        eprintln!("finch runtime trap: rt_alloc_obj called with null TypeDesc");
        std::process::abort();
    }
    // SAFETY: Caller guarantees `desc` is non-null and valid.
    // KANI: proof_arc_bimodal_inc_dec_and_alloc_conservation
    let desc_ref = unsafe { &*desc };
    let layout = fixed_object_layout(desc_ref);
    // SAFETY: `layout.size() >= OBJ_HEADER_SIZE > 0` and alignment is a valid power of two.
    // KANI: proof_arc_bimodal_inc_dec_and_alloc_conservation
    let raw = unsafe { alloc_zeroed(layout) };
    if raw.is_null() {
        handle_alloc_error(layout);
    }
    let hdr = raw.cast::<ObjHeader>();
    // SAFETY: `hdr` is aligned to at least `OBJ_HEADER_ALIGN` and has space for `ObjHeader`.
    // KANI: proof_arc_bimodal_inc_dec_and_alloc_conservation
    unsafe {
        hdr.write(ObjHeader::new_local(desc));
    }
    record_allocation();
    hdr
}

/// Allocates a new zero-initialized Finch heap object directly in `Shared(1)` (`-1`)
/// all-atomic mode (useful for concurrent baseline tests and shared runtime objects).
///
/// # Safety
/// `desc` must be a valid, non-null, 8-byte-aligned pointer to a `'static`
/// [`TypeDesc`] describing a fixed-size object.
// KANI: proof_arc_bimodal_inc_dec_and_alloc_conservation
pub unsafe fn alloc_obj_shared(desc: *const TypeDesc) -> *mut ObjHeader {
    if desc.is_null() {
        eprintln!("finch runtime trap: alloc_obj_shared called with null TypeDesc");
        std::process::abort();
    }
    // SAFETY: Caller guarantees `desc` is non-null and valid.
    // KANI: proof_arc_bimodal_inc_dec_and_alloc_conservation
    let desc_ref = unsafe { &*desc };
    let layout = fixed_object_layout(desc_ref);
    // SAFETY: `layout.size() >= OBJ_HEADER_SIZE > 0` and alignment is a valid power of two.
    // KANI: proof_arc_bimodal_inc_dec_and_alloc_conservation
    let raw = unsafe { alloc_zeroed(layout) };
    if raw.is_null() {
        handle_alloc_error(layout);
    }
    let hdr = raw.cast::<ObjHeader>();
    // SAFETY: `hdr` is aligned to at least `OBJ_HEADER_ALIGN` and has space for `ObjHeader`.
    // KANI: proof_arc_bimodal_inc_dec_and_alloc_conservation
    unsafe {
        hdr.write(ObjHeader::new_shared(desc));
    }
    record_allocation();
    hdr
}

/// Frees the backing allocation of a fixed-size object and updates telemetry.
///
/// # Safety
/// `obj` must have been allocated with `fixed_object_layout(desc)` and must no
/// longer be accessed after this call.
// KANI: proof_arc_bimodal_inc_dec_and_alloc_conservation
pub(crate) unsafe fn dealloc_fixed_object(obj: *mut ObjHeader, desc: &TypeDesc) {
    let layout = fixed_object_layout(desc);
    record_deallocation();
    // SAFETY: `obj` was allocated with `layout` via the global allocator.
    // KANI: proof_arc_bimodal_inc_dec_and_alloc_conservation
    unsafe {
        dealloc(obj.cast::<u8>(), layout);
    }
}

/// Copy the registered hook so cleanup runs after releasing the lock.
fn variable_storage_hook(type_id: u64) -> Option<VariableStorageFreeFn> {
    let guard = var_free_hooks().lock().unwrap_or_else(|e| e.into_inner());
    guard.get(&type_id).copied()
}

/// Frees raw storage for any object (fixed-size or registered `VARIABLE_SIZE`)
/// without running `drop_hook` or `destroy_fields`. Used by the cycle
/// collector's white sweep after outgoing edges have been queued.
///
/// # Safety
/// `obj` must be a valid, dead allocation whose outgoing references and weak
/// links have already been handled.
// KANI: proof_arc_object_rollback
pub(crate) unsafe fn dealloc_raw_storage_only(obj: *mut ObjHeader) {
    if obj.is_null() {
        return;
    }
    // SAFETY: `obj` still holds its valid `'static` `TypeDesc` pointer.
    // KANI: proof_arc_object_rollback
    let desc = unsafe { (*obj).desc() };
    if desc.flags.is_variable_size() {
        if let Some(free_fn) = variable_storage_hook(desc.type_id) {
            // SAFETY: Registered hook matches `desc.type_id` and frees only raw storage.
            // KANI: proof_arc_variable_storage
            unsafe {
                free_fn(obj);
            }
        } else {
            eprintln!(
                "finch runtime trap: missing variable storage free hook for type_id={}",
                desc.type_id
            );
            std::process::abort();
        }
    } else {
        // SAFETY: Fixed-size object allocated via `fixed_object_layout(desc)`.
        // KANI: proof_arc_object_rollback
        unsafe {
            dealloc_fixed_object(obj, desc);
        }
    }
}

/// Allocates a zero-initialized Finch heap object. Actor handles start in
/// shared mode so publication always stops at the handle, including when a
/// client promotes a container concurrently with a turn. Private fields retain
/// their own ARC modes.
///
/// # Safety
/// `desc` must point to an aligned static [`TypeDesc`] for a fixed-size
/// allocation with room for its header.
#[unsafe(no_mangle)]
// KANI: proof_arc_object_rollback
#[cfg_attr(
    kani,
    kani::requires(crate::kani_proofs::allocation::fixed_descriptor(desc))
)]
pub unsafe extern "C" fn rt_alloc_obj(desc: *const TypeDesc) -> *mut ObjHeader {
    // SAFETY: The caller supplies an aligned static fixed-layout descriptor.
    // KANI: proof_arc_object_rollback
    unsafe {
        if !desc.is_null() && (*desc).flags.is_actor() {
            alloc_obj_shared(desc)
        } else {
            alloc_obj_local(desc)
        }
    }
}

/// Deallocates raw object storage **without** invoking `Drop.drop` or
/// `destroy_fields` (used on failed/partial construction rollback where the
/// compiler already released initialized fields, `guide/src/structs-and-classes.md#classes-identity-and-mutable-state`).
///
/// Passing null is a safe no-op.
///
/// # Safety
/// If `obj` is non-null, the caller must hold the sole constructor claim
/// from `rt_alloc_obj` and have cleaned up any initialized fields. No weak
/// upgrade or other access may race rollback. Existing weak slots can be
/// read again once this operation has invalidated them.
#[unsafe(no_mangle)]
// KANI: proof_arc_object_rollback
#[cfg_attr(
    kani,
    kani::requires(crate::kani_proofs::allocation::rollback_or_empty(obj))
)]
pub unsafe extern "C" fn rt_dealloc_obj(obj: *mut ObjHeader) {
    if obj.is_null() {
        return;
    }
    // SAFETY: `obj` is live header memory owned exclusively by the caller.
    // KANI: proof_arc_object_rollback
    if unsafe { (*obj).is_buffered() } {
        // SAFETY: `obj` is buffered in the current task's suspect list.
        // KANI: proof_arc_partial_unlink
        unsafe {
            unlink_suspect_current(obj);
        }
    }
    // This ABI consumes an unpublished constructor claim, Local(+1) or
    // Shared(-1) for an actor. The caller excludes competing upgrades.
    // Mark it dead before invalidating observers. A normal final release
    // would also run hooks on fields the caller already cleaned up.
    // SAFETY: The caller exclusively owns this header until the raw free.
    // KANI: proof_arc_object_rollback
    unsafe {
        (*obj).count.store(0, Ordering::Release);
        invalidate_weak_for(obj);
    }
    // SAFETY: Caller guarantees fields were already cleaned up.
    // KANI: proof_arc_object_rollback
    unsafe {
        dealloc_raw_storage_only(obj);
    }
}

// ---------------------------------------------------------------------------
// Checked Bi-Modal Retain & Release
// ---------------------------------------------------------------------------

/// Atomically increments a non-zero strong count word (`Local` or `Shared`),
/// returning `Some(new_word)` on success or `None` if the count is already `0`.
/// Aborts on `MAX_STRONG_COUNT` overflow.
///
/// # Safety
/// `obj` must point to a readable `ObjHeader` that cannot be freed during this call.
// KANI: proof_arc_bimodal_inc_dec_and_alloc_conservation
pub(crate) unsafe fn try_inc_nonzero(obj: *mut ObjHeader) -> Option<isize> {
    // SAFETY: Caller guarantees `obj` is readable and not deallocated concurrently.
    // KANI: proof_arc_bimodal_inc_dec_and_alloc_conservation
    let hdr = unsafe { &*obj };
    let res = hdr
        .count
        .fetch_update(Ordering::Acquire, Ordering::Relaxed, |cur| {
            if cur == 0 {
                return None;
            }
            let mag = cur.unsigned_abs();
            if mag >= MAX_STRONG_COUNT {
                eprintln!("finch runtime trap: ARC strong reference count overflow");
                std::process::abort();
            }
            if cur > 0 {
                Some(cur + 1)
            } else {
                Some(cur - 1)
            }
        });
    match res {
        Ok(prev) => Some(if prev > 0 { prev + 1 } else { prev - 1 }),
        Err(_) => None,
    }
}

/// Increments the strong reference count of `obj` (supporting both `Local`
/// positive and `Shared` negative counts).
///
/// Null is a safe no-op. Traps (aborts) if attempting to retain a dead (`0`)
/// object or if the count would exceed `MAX_STRONG_COUNT`.
///
/// # Safety
/// If `obj` is non-null, the caller must hold a live strong reference to `obj`.
#[unsafe(no_mangle)]
// KANI: proof_arc_bimodal_inc_dec_and_alloc_conservation
#[cfg_attr(kani, kani::requires(crate::kani_proofs::arc::live_or_empty(obj)))]
pub unsafe extern "C" fn rt_rc_inc(obj: *mut ObjHeader) {
    if obj.is_null() {
        return;
    }
    // SAFETY: Caller holds a live strong claim on `obj`.
    // KANI: proof_arc_bimodal_inc_dec_and_alloc_conservation
    let hdr = unsafe { &*obj };
    let word = hdr.count.load(Ordering::Relaxed);
    if word > 0 {
        // Local mode: owning task has exclusive access to `count`.
        if (word as usize) >= MAX_STRONG_COUNT {
            eprintln!("finch runtime trap: ARC local strong reference count overflow");
            std::process::abort();
        }
        hdr.count.store(word + 1, Ordering::Relaxed);
        // Clear Purple color on retain so surviving candidates skip unnecessary scans.
        if hdr.cycle_color() == CycleColor::Purple {
            hdr.set_cycle_color(CycleColor::Black);
        }
    } else if word < 0 {
        // Prevent a client claim moving from one graph node to another
        // during the actor collector's final reachability check. No release
        // takes this gate, and leaf objects never participate in a cycle.
        // SAFETY: The caller owns a live strong claim with a static descriptor.
        // KANI: proof_arc_bimodal_inc_dec_and_alloc_conservation
        let _retain = unsafe { hdr.desc() }
            .visit_strong
            .map(|_| super::actors::retain_guard());
        // Shared mode: checked atomic increment (more negative = higher count).
        let updated = hdr
            .count
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |cur| {
                if cur == 0 {
                    eprintln!("finch runtime trap: attempted to resurrect dead ARC object");
                    std::process::abort();
                }
                let mag = cur.unsigned_abs();
                if mag >= MAX_STRONG_COUNT {
                    eprintln!("finch runtime trap: ARC shared strong reference count overflow");
                    std::process::abort();
                }
                if cur < 0 {
                    Some(cur - 1)
                } else {
                    Some(cur + 1)
                }
            });
        debug_assert!(updated.is_ok());
    } else {
        eprintln!("finch runtime trap: attempted to retain dead (count == 0) ARC object");
        std::process::abort();
    }
}

/// Pure bi-modal strong-release transition outcome computed by [`rc_dec_step_kernel`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RcDecStep {
    /// Null pointer or non-final release that needs no further action.
    KeepAlive,
    /// Non-final local release that may need suspect buffering if `can_cycle()`.
    CheckSuspect,
    /// Final strong count reached zero (with `Acquire` synchronization for shared);
    /// caller owns exclusive destruction of the object.
    DestroyNow,
}

/// Pure bi-modal ARC release state-transition kernel (`Local(+n)` and `Shared(-n)`),
/// decoupled from thread-local suspect buffering and iterative destruction so Kani
/// can symbolically verify every count transition directly.
///
/// # Safety
/// If `obj` is non-null, the caller transfers one owned strong claim on `obj`.
// KANI: proof_arc_bimodal_inc_dec_and_alloc_conservation
#[inline]
#[cfg_attr(
    kani,
    kani::requires(crate::kani_proofs::arc::releasable_or_empty(obj))
)]
pub(crate) unsafe fn rc_dec_step_kernel(obj: *mut ObjHeader, check_cyclic: bool) -> RcDecStep {
    if obj.is_null() {
        return RcDecStep::KeepAlive;
    }
    // SAFETY: Caller transfers one live strong claim on `obj`.
    // KANI: proof_arc_bimodal_inc_dec_and_alloc_conservation
    let hdr = unsafe { &*obj };
    let word = hdr.count.load(Ordering::Relaxed);
    if word > 0 {
        // Local mode: exclusive access on owning task.
        let next = word - 1;
        hdr.count.store(next, Ordering::Relaxed);
        if next == 0 {
            RcDecStep::DestroyNow
        } else if check_cyclic {
            RcDecStep::CheckSuspect
        } else {
            RcDecStep::KeepAlive
        }
    } else if word < 0 {
        // Shared mode: atomic decrement (`-n + 1 = -(n - 1)`), with Release
        // ordering to publish prior reads/writes to the eventual destroyer.
        let prev = hdr.count.fetch_add(1, Ordering::Release);
        if prev == 0 {
            eprintln!("finch runtime trap: double release on dead ARC object");
            std::process::abort();
        }
        if prev == -1 {
            // Final shared release won: synchronize with all prior releases.
            acquire_final_release!(hdr.count);
            RcDecStep::DestroyNow
        } else {
            RcDecStep::KeepAlive
        }
    } else {
        eprintln!("finch runtime trap: double release on dead (count == 0) ARC object");
        std::process::abort();
    }
}

/// Internal release implementation shared by `rt_rc_dec`, `rt_rc_dec_acyclic`,
/// and `rt_rc_dec_cyclic`.
///
/// # Safety
/// If `obj` is non-null, the caller transfers one owned strong claim on `obj`.
// KANI: proof_arc_release_dispatch
#[inline]
unsafe fn rc_dec_impl(obj: *mut ObjHeader, check_cyclic: bool) {
    // SAFETY: Caller transfers one owned strong claim on `obj`.
    // KANI: proof_arc_release_dispatch
    match unsafe { rc_dec_step_kernel(obj, check_cyclic) } {
        RcDecStep::KeepAlive => {}
        RcDecStep::DestroyNow => {
            // SAFETY: Count reached 0 with exclusive ownership transferred here.
            // KANI: proof_arc_release_dispatch
            unsafe {
                destroy_object_iterative(obj);
            }
        }
        RcDecStep::CheckSuspect => {
            // SAFETY: `obj` is still live (`next > 0`) and carries a valid `TypeDesc`.
            // KANI: proof_arc_partial_unlink
            let desc = unsafe { (*obj).desc() };
            if desc.flags.can_cycle() {
                // SAFETY: `obj` is live, local, and potentially cyclic.
                // KANI: proof_arc_partial_unlink
                unsafe {
                    record_suspect_current(obj);
                }
            }
        }
    }
}

/// Releases one strong claim on `obj`, inspecting `TypeDesc::flags.can_cycle()`
/// for local non-final releases. Null is a safe no-op.
///
/// # Safety
/// If `obj` is non-null, the caller must transfer one owned strong claim on `obj`.
#[unsafe(no_mangle)]
// KANI: proof_arc_release_dispatch
pub unsafe extern "C" fn rt_rc_dec(obj: *mut ObjHeader) {
    // SAFETY: Forwarded from caller contract.
    // KANI: proof_arc_release_dispatch
    unsafe { rc_dec_impl(obj, true) };
}

/// Releases one strong claim on an object statically known to be acyclic
/// (`!can_cycle`), bypassing suspect buffering. Null is a safe no-op.
///
/// # Safety
/// If `obj` is non-null, the caller must transfer one owned strong claim on `obj`.
#[unsafe(no_mangle)]
// KANI: proof_arc_release_dispatch
pub unsafe extern "C" fn rt_rc_dec_acyclic(obj: *mut ObjHeader) {
    // SAFETY: Forwarded from caller contract.
    // KANI: proof_arc_release_dispatch
    unsafe { rc_dec_impl(obj, false) };
}

/// Releases one strong claim on a potentially cyclic object (`can_cycle`),
/// recording non-final local releases as purple suspects in the current task's
/// suspect list (`guide/src/structs-and-classes.md#breaking-reference-cycles-with-weak-var`). Null is a safe no-op.
///
/// # Safety
/// If `obj` is non-null, the caller must transfer one owned strong claim on `obj`.
#[unsafe(no_mangle)]
// KANI: proof_arc_partial_unlink
pub unsafe extern "C" fn rt_rc_dec_cyclic(obj: *mut ObjHeader) {
    // SAFETY: Forwarded from caller contract.
    // KANI: proof_arc_partial_unlink
    unsafe { rc_dec_impl(obj, true) };
}

/// Returns `true` if `obj` is non-null and its strong reference count is
/// currently `1` (either `Local(1)` or `Shared(1)`), using `Acquire` ordering.
///
/// Never demotes `obj` (`guide/src/stdlib/intro.md#value-vs-reference-semantics`).
///
/// # Safety
/// If `obj` is non-null, the caller must hold a live strong reference to `obj`.
#[unsafe(no_mangle)]
// KANI: proof_arc_bimodal_inc_dec_and_alloc_conservation
pub unsafe extern "C" fn rt_rc_is_unique(obj: *const ObjHeader) -> bool {
    if obj.is_null() {
        return false;
    }
    // SAFETY: Caller holds a live strong reference to `obj`.
    // KANI: proof_arc_bimodal_inc_dec_and_alloc_conservation
    unsafe { (*obj).is_unique() }
}

// ---------------------------------------------------------------------------
// Lazy CoW Buffer Demotion (`guide/src/stdlib/intro.md#value-vs-reference-semantics`)
// ---------------------------------------------------------------------------

/// Checks whether private CoW buffer `buf` is exclusively owned with zero active
/// foreign borrows and, if it is in `Shared(1)` (`-1`) mode, lazily demotes the
/// outer buffer to `Local(1)` (`+1`) while leaving all child elements in their
/// own modes (`guide/src/stdlib/intro.md#value-vs-reference-semantics`).
///
/// Returns `true` iff `buf` is non-null, unpinned, unbuffered, and now in
/// `Local(1)` mode ready for in-place mutation.
///
/// **Call ONLY at proven exclusive in-place CoW mutation sites.** Reads, drops,
/// and retains must NEVER call this function.
///
/// # Safety
/// If `buf` is non-null, the caller must hold exclusive control over the single
/// handle being mutated (so no concurrent task can mutate or retain through this
/// handle while this check executes), and `buf` must be a private CoW buffer
/// (no weak handles or interior borrows).
// KANI: proof_arc_buffer_cow_exclusivity_and_demotion
pub unsafe fn try_demote_unique_cow_buffer(buf: *mut BufferHeader) -> bool {
    if buf.is_null() {
        return false;
    }
    // SAFETY: Caller holds an owned handle to `buf`.
    // KANI: proof_arc_buffer_cow_exclusivity_and_demotion
    let buf_ref = unsafe { &*buf };
    if buf_ref.foreign_borrows.load(Ordering::Acquire) != 0 {
        return false;
    }
    if buf_ref.header.is_buffered() {
        return false;
    }
    let word = buf_ref.header.count.load(Ordering::Acquire);
    if word == 1 {
        return true;
    }
    if word == -1 {
        // Acquire load of `-1` synchronizes with all prior remote `Release`
        // decrements. Because this is a private CoW buffer with no weak links
        // and zero foreign borrows, no other task can hold or acquire a claim.
        buf_ref.header.count.store(1, Ordering::Release);
        TELEMETRY.demotions.fetch_add(1, Ordering::Relaxed);
        return true;
    }
    false
}

// ---------------------------------------------------------------------------
// Publication Promotion (`guide/src/isolation-and-sending.md`)
// ---------------------------------------------------------------------------

extern "C" fn push_child_to_worklist(child: *mut ObjHeader, ctx: *mut u8) {
    if child.is_null() {
        return;
    }
    // SAFETY: `ctx` is a valid `&mut Vec<*mut ObjHeader>` passed by the caller
    // of `visit_strong`.
    // KANI: proof_arc_publication_promotion_monotonicity
    let work = unsafe { &mut *ctx.cast::<Vec<*mut ObjHeader>>() };
    work.push(child);
}

/// Pure TLS-free kernel flipping an unbuffered `Local` `ObjHeader` into `Shared`
/// mode (`+n -> -n`) and resetting any non-Black cycle color.
///
/// # Safety
/// `obj` must be null or a valid, live `ObjHeader` under exclusive task-local access.
// KANI: proof_arc_publication_promotion_monotonicity
#[inline]
pub(crate) unsafe fn flip_unbuffered_header_to_shared(obj: *mut ObjHeader) {
    if obj.is_null() {
        return;
    }
    // SAFETY: `obj` is live under exclusive task access.
    // KANI: proof_arc_publication_promotion_monotonicity
    let hdr = unsafe { &*obj };
    if hdr.cycle_color() != CycleColor::Black {
        hdr.set_cycle_color(CycleColor::Black);
    }
    let cur = hdr.count.load(Ordering::Relaxed);
    if cur > 0 {
        hdr.count.store(-cur, Ordering::Release);
    }
}

/// Flips a single live `Local` `ObjHeader` into `Shared` mode (`+n -> -n`),
/// unlinking it from any local suspect list and resetting non-Black color.
///
/// # Safety
/// `obj` must be a valid, live `ObjHeader` under exclusive task-local access.
// KANI: proof_arc_publication_promotion_monotonicity
pub(crate) unsafe fn flip_local_header_to_shared(obj: *mut ObjHeader) {
    if obj.is_null() {
        return;
    }
    // SAFETY: `obj` was discovered live and local under exclusive task access.
    // KANI: proof_arc_publication_promotion_monotonicity
    if unsafe { (*obj).is_buffered() } {
        // Shared objects must never remain in a task's local suspect list.
        // SAFETY: `obj` is buffered in the current task's suspect list.
        // KANI: proof_arc_publication_promotion_monotonicity
        unsafe {
            unlink_suspect_current(obj);
        }
    }
    // SAFETY: `obj` is unbuffered and live under exclusive task access.
    // KANI: proof_arc_publication_promotion_monotonicity
    unsafe {
        flip_unbuffered_header_to_shared(obj);
    }
}

/// Promotes `root` and all reachable local strong descendants to `Shared`
/// (atomic negative count) mode using a two-phase iterative worklist DFS
/// (`guide/src/isolation-and-sending.md`).
///
/// Already-shared subtrees are skipped, diamonds are visited and converted
/// exactly once, and discovery completes before any count word is flipped so
/// scratch allocation failure can never leave a partially promoted graph.
///
/// # Safety
/// If `root` is non-null, the caller must hold a live strong reference to `root`
/// and have exclusive task-local access to the local portion of the reachable
/// graph prior to cross-task publication.
#[unsafe(no_mangle)]
// KANI: proof_arc_publication_promotion_monotonicity
pub unsafe extern "C" fn rt_make_shared(root: *mut ObjHeader) {
    if root.is_null() {
        return;
    }
    // Fast skip: already shared or dead.
    // SAFETY: Caller holds a live strong reference to `root`.
    // KANI: proof_arc_publication_promotion_monotonicity
    if unsafe { (*root).count.load(Ordering::Acquire) } <= 0 {
        return;
    }

    // Phase 1: complete iterative DFS discovery before flipping any header.
    let mut work: Vec<*mut ObjHeader> = Vec::with_capacity(16);
    #[cfg(not(kani))]
    let mut visited: HashSet<usize> = HashSet::with_capacity(16);
    // The single-object proof never needs the OS entropy used by RandomState.
    // Keep the same set and insertion logic with a reproducible hash seed.
    #[cfg(kani)]
    let mut visited = {
        use std::hash::{BuildHasherDefault, DefaultHasher};
        HashSet::<usize, BuildHasherDefault<DefaultHasher>>::with_capacity_and_hasher(
            16,
            Default::default(),
        )
    };
    let mut ordered: Vec<*mut ObjHeader> = Vec::with_capacity(16);
    work.push(root);

    while let Some(x) = work.pop() {
        if x.is_null() {
            continue;
        }
        let addr = x.addr();
        if !visited.insert(addr) {
            continue;
        }
        // SAFETY: `x` is reachable from live `root` via strong edges.
        // KANI: proof_arc_publication_promotion_monotonicity
        let word = unsafe { (*x).count.load(Ordering::Acquire) };
        if word <= 0 {
            // Already shared (or dead): skip its subtree per promotion invariant.
            continue;
        }
        ordered.push(x);

        // SAFETY: `x` carries a valid `'static` `TypeDesc`.
        // KANI: proof_arc_publication_promotion_monotonicity
        let desc = unsafe { (*x).desc() };
        // SAFETY: `desc.payload_offset` is within `x`.
        // KANI: proof_arc_publication_promotion_monotonicity
        let payload = unsafe { x.cast::<u8>().add(desc.payload_offset) };
        if let Some(visit) = desc.visit_strong {
            visit(
                payload,
                push_child_to_worklist,
                core::ptr::addr_of_mut!(work).cast::<u8>(),
            );
        } else if let Some(promote_children) = desc.promote_children {
            promote_children(payload);
        }
    }

    // Phase 2: convert every discovered local node to `Shared`, keeping its magnitude.
    for x in ordered {
        // SAFETY: `x` was discovered live and local under exclusive task access.
        // KANI: proof_arc_publication_promotion_monotonicity
        unsafe {
            flip_local_header_to_shared(x);
        }
    }
}

/// Whether an object keeps its count local when an exclusively transferred
/// graph changes tasks. Only an identity without `Send` is private by itself.
/// A closure environment, buffer or box is as shareable as the objects it
/// holds, which its own flags cannot say when it captures another closure.
#[inline]
const fn is_private_identity(flags: TypeFlags) -> bool {
    flags.is_class() && !flags.is_shareable()
}

/// Promotes the local descendants of an exclusively transferred (`sending`)
/// graph that another task may also hold, while keeping private objects in
/// `Local` mode (`guide/src/isolation-and-sending.md`,
/// `guide/src/stdlib/prelude.md#scoped`).
///
/// A private object is a class without `Send`, or an unflagged container that
/// reaches one. The front end allows only one task to hold such a graph. It
/// does allow a closure whose captures are all shareable to have owners in
/// several tasks, including one captured by a second closure.
///
/// # Safety
/// If `root` is non-null, the caller must hold a live strong reference to `root`
/// and have exclusive task-local access to the local portion of the graph prior
/// to transfer.
#[unsafe(no_mangle)]
// KANI: proof_arc_publication_promotion_monotonicity
pub unsafe extern "C" fn rt_make_shared_leaves(root: *mut ObjHeader) {
    if root.is_null() {
        return;
    }

    let mut work: Vec<*mut ObjHeader> = Vec::with_capacity(16);
    let mut visited: HashSet<usize> = HashSet::with_capacity(16);
    let mut local: Vec<*mut ObjHeader> = Vec::with_capacity(16);
    // Unflagged containers by the address of each child they hold.
    let mut holders: HashMap<usize, Vec<usize>> = HashMap::new();
    let mut private: Vec<usize> = Vec::new();
    work.push(root);

    while let Some(x) = work.pop() {
        if x.is_null() {
            continue;
        }
        let addr = x.addr();
        if !visited.insert(addr) {
            continue;
        }
        // SAFETY: `x` is reachable from live `root` via strong edges.
        // KANI: proof_arc_publication_promotion_monotonicity
        let word = unsafe { (*x).count.load(Ordering::Acquire) };
        if word <= 0 {
            // Already shared (or dead): skip its subtree.
            continue;
        }
        // SAFETY: `x` carries a valid `'static` `TypeDesc`.
        // KANI: proof_arc_publication_promotion_monotonicity
        let desc = unsafe { (*x).desc() };
        local.push(x);
        if is_private_identity(desc.flags) {
            private.push(addr);
        }
        // Always traverse children to reach shareable leaves underneath local classes.
        // SAFETY: `desc.payload_offset` is within `x`.
        // KANI: proof_arc_publication_promotion_monotonicity
        let payload = unsafe { x.cast::<u8>().add(desc.payload_offset) };
        if let Some(visit) = desc.visit_strong {
            let first_child = work.len();
            visit(
                payload,
                push_child_to_worklist,
                core::ptr::addr_of_mut!(work).cast::<u8>(),
            );
            if !desc.flags.is_shareable() && !desc.flags.is_class() {
                for child in work.iter().skip(first_child) {
                    holders.entry(child.addr()).or_default().push(addr);
                }
            }
        }
    }

    // A container of a private object is private too, through any nesting.
    let mut keep_local: HashSet<usize> = HashSet::new();
    while let Some(addr) = private.pop() {
        if keep_local.insert(addr)
            && let Some(owners) = holders.get(&addr)
        {
            private.extend(owners);
        }
    }

    for x in local {
        if keep_local.contains(&x.addr()) {
            continue;
        }
        // SAFETY: `x` is a live local node discovered in Phase 1.
        // KANI: proof_arc_publication_promotion_monotonicity
        unsafe {
            flip_local_header_to_shared(x);
        }
    }
}
