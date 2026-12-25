//! ARC allocation, bi-modal Local/Shared reference counting, publication
//! promotion, lazy CoW demotion, and global allocation telemetry
//! (`guide/src/stdlib/intro.md#value-vs-reference-semantics`, `guide/src/stdlib/intro.md#value-vs-reference-semantics`).

use std::alloc::{Layout, alloc_zeroed, dealloc, handle_alloc_error};
use std::sync::atomic::{AtomicUsize, Ordering};

use finch_abi::{
    BufferHeader, CycleColor, MAX_STRONG_COUNT, OBJ_HEADER_ALIGN, OBJ_HEADER_SIZE, ObjHeader,
    TypeDesc, UNCOUNTED,
};

use crate::arc::actors::roots;
use crate::arc::cycles::{
    record_suspect_current, try_unlink_suspect_current, unlink_suspect_current,
};
use crate::arc::destroy::destroy_object_iterative;
use crate::arc::weak::invalidate_weak_for;
use crate::collections::array::ElemOps;
use crate::stream::elem_box::elem_promote;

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
    visits: AtomicUsize,
}

static TELEMETRY: Telemetry = Telemetry {
    live: AtomicUsize::new(0),
    allocations: AtomicUsize::new(0),
    deallocations: AtomicUsize::new(0),
    drops: AtomicUsize::new(0),
    demotions: AtomicUsize::new(0),
    visits: AtomicUsize::new(0),
};

/// Whether this build counts. A shared counter makes tasks that allocate wait
/// for each other, so only tests and proofs do.
pub(crate) const COUNTING: bool = cfg!(any(test, kani, feature = "telemetry"));

/// Adds one to a counter in the builds that count.
#[inline]
fn count(counter: &AtomicUsize) {
    if COUNTING {
        counter.fetch_add(1, Ordering::Relaxed);
    }
}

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

/// Returns the cumulative number of references that a walk for publication or
/// transfer has followed, also to an object that is shared already.
pub fn total_visits() -> usize {
    TELEMETRY.visits.load(Ordering::Acquire)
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
    count(&TELEMETRY.live);
    count(&TELEMETRY.allocations);
}

#[inline]
pub(crate) fn record_deallocation() {
    if COUNTING {
        let prev = TELEMETRY.live.fetch_sub(1, Ordering::Release);
        debug_assert!(prev > 0, "LIVE_ALLOCATIONS underflow");
    }
    count(&TELEMETRY.deallocations);
}

#[inline]
pub(crate) fn record_visit() {
    count(&TELEMETRY.visits);
}

#[inline]
pub(crate) fn record_drop_hook() {
    count(&TELEMETRY.drops);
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

/// Frees raw storage for a fixed-size object or built-in collection buffer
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
        use crate::collections::{
            DictOps, SetOps, array,
            storage::{self, Storage},
            string, table,
        };
        let Some(layout) = storage::for_descriptor(desc) else {
            eprintln!(
                "finch runtime trap: unknown variable buffer type_id={}",
                desc.type_id
            );
            std::process::abort();
        };
        // SAFETY: Each built-in ID chooses the corresponding allocation
        // layout. Every element has been released or moved already.
        // KANI: proof_arc_variable_storage
        unsafe {
            match layout {
                Storage::Array => array::array_free_storage_only(obj),
                Storage::Dictionary => table::free_storage::<DictOps>(obj),
                Storage::Set => table::free_storage::<SetOps>(obj),
                Storage::String => string::string_free_storage_only(obj),
                #[cfg(all(feature = "kani-check", not(kani)))]
                Storage::Probe => crate::kani_proofs::retire::free(obj),
            }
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
        if !desc.is_null() {
            let d = &*desc;
            if (d.flags.is_actor() || d.flags.is_mutex())
                && d.flags.can_cycle()
                && d.visit_strong.is_some()
            {
                super::actors::gate::enable();
            }
        }
        if !desc.is_null() && (*desc).flags.is_actor() {
            alloc_obj_shared(desc)
        } else {
            alloc_obj_local(desc)
        }
    }
}

/// Takes a dying object off the list that its `buffered` bit stands for. That
/// is the table of roots for a shared mutex or actor, and the list of suspects
/// of this task for any other object.
///
/// # Safety
/// `obj` has its header and all its fields, and nobody has a claim on it. A
/// local one is a suspect of the current task.
// KANI: proof_search_roots
pub(crate) unsafe fn unlink_buffered(obj: *mut ObjHeader) {
    // SAFETY: The caller keeps the object until this returns.
    // KANI: proof_search_roots
    let noted = unsafe {
        let desc = (*obj).desc();
        roots::can_close_cycle(desc)
            .then(|| roots::leave(obj))
            .flatten()
    };
    match noted {
        // The search must know before this object loses a field.
        Some(true) => super::actors::report_note(obj.addr()),
        Some(false) => {}
        // SAFETY: The only other list belongs to the current task. A mutex can
        // die there before it was ever shared.
        // KANI: proof_arc_partial_unlink
        None => unsafe { unlink_suspect_current(obj) },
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
        // SAFETY: `obj` still has its header. No task can reach it.
        // KANI: proof_arc_partial_unlink
        unsafe {
            unlink_buffered(obj);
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
    } else if word == UNCOUNTED {
        // It lasts as long as the program, perhaps in read-only memory.
    } else if word < 0 {
        // The actor collector must hear of a client claim that moves from one
        // graph node to another during its last comparison. No release takes
        // this gate, and leaf objects never participate in a cycle.
        // SAFETY: The caller owns a live strong claim with a static descriptor.
        // KANI: proof_arc_bimodal_inc_dec_and_alloc_conservation
        let retain = unsafe { hdr.desc() }
            .visit_strong
            .and_then(|_| super::actors::retain_guard_if_enabled());
        // Shared mode: atomic increment (more negative = higher count).
        let prev = hdr.count.fetch_sub(1, Ordering::Relaxed);
        if prev >= 0 || prev <= -(MAX_STRONG_COUNT as isize) {
            eprintln!("finch runtime trap: ARC shared strong reference count invalid or overflow");
            std::process::abort();
        }
        if let Some(retain) = retain {
            retain.report(obj.addr());
        }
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
#[inline(always)]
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
    } else if word == UNCOUNTED {
        RcDecStep::KeepAlive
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
// Each release runs this. As a function of its own it costs up to 20% in a
// loop that makes small lists, and `check_cyclic` is known at each caller.
#[inline(always)]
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
/// Returns `true` iff `buf` is non-null, unpinned, off every suspect list, and
/// now in `Local(1)` mode ready for in-place mutation. A local buffer with one
/// claim leaves the list of the current task here. A shared one that is on a
/// list is refused.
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
    let word = buf_ref.header.count.load(Ordering::Acquire);
    if word == 1 {
        if buf_ref.header.is_buffered() {
            // The caller's claim is the only one, so the buffer is alive
            // whatever a search for circles would find. The edit may move it,
            // and the list of candidates must not keep the old address. A
            // later release that leaves a claim puts it on the list again.
            // Without this, an array whose elements can close a circle was
            // copied whole at every edit after `items = items.appending(x)`.
            // If the list is in use or another list holds the buffer, the
            // edit copies as before.
            // SAFETY: The header is live and local, and the caller owns it.
            // KANI: proof_arc_buffer_cow_exclusivity_and_demotion
            return unsafe { try_unlink_suspect_current(buf.cast::<ObjHeader>()) };
        }
        return true;
    }
    if buf_ref.header.is_buffered() {
        return false;
    }
    if word == -1 {
        // Acquire load of `-1` synchronizes with all prior remote `Release`
        // decrements. Because this is a private CoW buffer with no weak links
        // and zero foreign borrows, no other task can hold or acquire a claim.
        buf_ref.header.count.store(1, Ordering::Release);
        count(&TELEMETRY.demotions);
        return true;
    }
    false
}

/// As [`try_demote_unique_cow_buffer`], but a shareable buffer with counted
/// children stays shared. Publishing it again then costs nothing, because a
/// walk stops at a shared header.
///
/// Every child of a shared buffer is shared. The caller must keep it that way
/// and pass each new child to [`share_child`] before it writes the child.
///
/// # Safety
/// As for [`try_demote_unique_cow_buffer`]. `counted` tells whether the
/// elements hold claims.
// KANI: proof_shared_edit_claim
#[inline]
pub(crate) unsafe fn try_edit_unique_cow_buffer(buf: *mut BufferHeader, counted: bool) -> bool {
    // SAFETY: The caller holds a claim on `buf`, unless it is null. The exact
    // word -1 is the only claim, without a mark of the collector. Acquire
    // orders the edit after everything that earlier owners did.
    // KANI: proof_shared_edit_claim
    unsafe {
        if counted
            && !buf.is_null()
            && (*buf).header.count.load(Ordering::Acquire) == -1
            && (*buf).header.desc().flags.is_shareable()
        {
            return (*buf).foreign_borrows.load(Ordering::Acquire) == 0
                && !(*buf).header.is_buffered();
        }
        try_demote_unique_cow_buffer(buf)
    }
}

/// Shares a value that is about to be written into `buf`, if `buf` is shared.
///
/// # Safety
/// `buf` must be a live buffer that only the caller can reach. `child` must
/// hold an initialized value for `ops`, whose private part belongs to the
/// current task.
// KANI: proof_shared_edit_child
#[inline]
pub(crate) unsafe fn share_child(buf: *mut BufferHeader, child: *const u8, ops: &ElemOps) {
    // SAFETY: The value is initialized, and only this task can reach what is
    // still private in it. The walk changes counts but not the value.
    // KANI: proof_shared_edit_child
    unsafe {
        if ops.retain.is_some() && (*buf).header.count.load(Ordering::Relaxed) < 0 {
            elem_promote(child.cast_mut(), ops);
        }
    }
}

/// Whether `child` may be written into `buf` now. A shared buffer takes only
/// shared children.
///
/// # Safety
/// `buf` must be a live buffer and `child` an initialized value for `ops`.
// KANI: proof_shared_edit_child
pub(crate) unsafe fn admits_child(
    buf: *const BufferHeader,
    child: *const u8,
    ops: &ElemOps,
) -> bool {
    extern "C" fn check(child: *mut ObjHeader, all_shared: *mut u8) {
        // SAFETY: The visitor passes a live child, and the flag outlives it.
        // KANI: proof_shared_edit_child
        unsafe {
            if !child.is_null() && (*child).count.load(Ordering::Relaxed) > 0 {
                *all_shared.cast::<bool>() = false;
            }
        }
    }
    let mut all_shared = true;
    // SAFETY: The value is initialized, and the visit only reads it.
    // KANI: proof_shared_edit_child
    unsafe {
        if (*buf).header.count.load(Ordering::Relaxed) < 0
            && let Some(visit) = ops.visit_strong
        {
            visit(child.cast_mut(), check, (&raw mut all_shared).cast());
        }
    }
    all_shared
}

/// Gives `next` the mode of the buffer whose children it took over.
///
/// # Safety
/// `next` must be a new buffer that only the caller can reach, and `old` the
/// live buffer that it replaces. If `old` is shared, every child in `next`
/// must be shared.
// KANI: proof_shared_edit_child
#[inline]
pub(crate) unsafe fn keep_mode(old: *const BufferHeader, next: *mut BufferHeader) {
    // SAFETY: Both headers are live, and the new one is not in a suspect list.
    // KANI: proof_shared_edit_child
    unsafe {
        if (*old).header.count.load(Ordering::Relaxed) < 0 {
            flip_unbuffered_header_to_shared(next.cast());
        }
    }
}

// ---------------------------------------------------------------------------
// Publication Promotion (`guide/src/isolation-and-sending.md`)
// ---------------------------------------------------------------------------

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
// KANI: proof_cycle_task_unlink
pub(crate) unsafe fn flip_local_header_to_shared(obj: *mut ObjHeader) {
    if obj.is_null() {
        return;
    }
    // SAFETY: `obj` was discovered live and local under exclusive task access.
    // KANI: proof_cycle_task_unlink
    if unsafe { (*obj).is_buffered() } {
        // Shared objects must never remain in a task's local suspect list.
        // SAFETY: `obj` is buffered in the current task's suspect list.
        // KANI: proof_cycle_task_unlink
        unsafe {
            unlink_suspect_current(obj);
        }
    }
    // SAFETY: `obj` is unbuffered and live under exclusive task access.
    // KANI: proof_cycle_task_unlink
    unsafe {
        flip_unbuffered_header_to_shared(obj);
    }
}

/// Promotes the local strong graph to shared ARC. Visit each allocation
/// at most once, skipping shared subtrees. Enumerate strong fields before
/// changing the discovered counts so cycles and diamonds keep their edges.
///
/// # Safety
/// The caller must hold a live root (or pass null). It is the only task with a
/// path to the local descendants until this returns, because nobody has
/// published them. See `publication::publish` for who ensures this.
#[unsafe(no_mangle)]
// KANI: proof_publication_graph
pub unsafe extern "C" fn rt_make_shared(root: *mut ObjHeader) {
    // SAFETY: The caller holds the graph throughout publication.
    // KANI: proof_publication_graph
    unsafe { super::publication::publish::<false>(root) };
}

/// Promotes the local descendants of an exclusively transferred (`move`)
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
/// If `root` is non-null, the caller must hold a live strong reference to it.
/// It is the only task with a path to the local part of the graph, and the
/// receiver becomes the only one. The front end rejects a sender that keeps
/// using a moved value, and the handoff pass ends its aliases before this.
#[unsafe(no_mangle)]
// KANI: proof_publication_transfer
pub unsafe extern "C" fn rt_make_shared_leaves(root: *mut ObjHeader) {
    // SAFETY: The caller transfers the local graph to one new task.
    // KANI: proof_publication_transfer
    unsafe { super::publication::publish::<true>(root) };
}
