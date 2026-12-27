//! Heap outcome records for out-of-line cancellable call payloads
//! (historical design archive: `book/cranelift.md#a-later-call-with-three-exits`).

use std::alloc::{Layout, alloc_zeroed, dealloc, handle_alloc_error};
use std::sync::atomic::{AtomicUsize, Ordering};

use finch_abi::{OUTCOME_HEADER_SIZE, OutcomeHeader, STACK_ALIGNMENT_BYTES};

use crate::arc::header::COUNTING;

/// Global count of currently live `OutcomeHeader` allocations (telemetry for leak checks).
static LIVE_OUTCOMES: AtomicUsize = AtomicUsize::new(0);

/// Returns the number of currently live heap outcome allocations.
pub fn live_outcomes() -> usize {
    LIVE_OUTCOMES.load(Ordering::Acquire)
}

/// Computes the exact allocation layout for an outcome record with `payload_size` bytes.
pub(crate) fn outcome_layout(payload_size: u32) -> Option<Layout> {
    let total = OUTCOME_HEADER_SIZE.checked_add(payload_size as usize)?;
    Layout::from_size_align(total, STACK_ALIGNMENT_BYTES).ok()
}

/// Returns a mutable pointer to the payload region immediately following `header`.
///
/// # Safety
/// `header` must be a valid non-null pointer allocated by [`rt_outcome_new`].
// KANI: proof_arc_outcome_layout_and_lifecycle
pub unsafe fn outcome_payload_ptr(header: *mut OutcomeHeader) -> *mut u8 {
    debug_assert!(!header.is_null(), "outcome_payload_ptr called with null");
    // SAFETY: `rt_outcome_new` allocates `OUTCOME_HEADER_SIZE + payload_size`
    // bytes aligned to 16 bytes; offset `OUTCOME_HEADER_SIZE` (16) is within the
    // same allocation and 16-byte aligned.
    // KANI: proof_arc_outcome_layout_and_lifecycle
    unsafe { header.cast::<u8>().add(OUTCOME_HEADER_SIZE) }
}

/// Allocates a zero-initialized heap outcome record with `payload_size` trailing bytes.
/// Generated code no longer calls this: a caller keeps the record in its own frame.
///
/// # Safety
/// Caller owns the returned pointer and must release it exactly once via
/// [`rt_outcome_free`].
#[unsafe(no_mangle)]
// KANI: proof_arc_outcome_layout_and_lifecycle
pub unsafe extern "C" fn rt_outcome_new(payload_size: u32) -> *mut OutcomeHeader {
    let Some(layout) = outcome_layout(payload_size) else {
        eprintln!("finch runtime trap: outcome allocation size overflow");
        std::process::abort();
    };
    // SAFETY: `layout.size() >= OUTCOME_HEADER_SIZE == 16 > 0` and alignment is 16.
    // KANI: proof_arc_outcome_layout_and_lifecycle
    let raw = unsafe { alloc_zeroed(layout) };
    if raw.is_null() {
        handle_alloc_error(layout);
    }
    let header_ptr = raw.cast::<OutcomeHeader>();
    // SAFETY: `header_ptr` is non-null, 16-byte aligned (>= align_of::<OutcomeHeader>()),
    // and valid for writes of `OUTCOME_HEADER_SIZE` bytes.
    // KANI: proof_arc_outcome_layout_and_lifecycle
    unsafe {
        header_ptr.write(OutcomeHeader::new(payload_size));
    }
    if COUNTING {
        LIVE_OUTCOMES.fetch_add(1, Ordering::Relaxed);
    }
    header_ptr
}

/// Frees a heap outcome record previously allocated by [`rt_outcome_new`].
/// Generated code no longer calls this either.
///
/// Passing a null pointer is a safe no-op.
///
/// # Safety
/// If `outcome` is non-null, it must have been returned by [`rt_outcome_new`]
/// and must still contain its original `payload_size`. The caller must have
/// consumed or released any initialized payload and must not have freed the record.
#[unsafe(no_mangle)]
// KANI: proof_arc_outcome_layout_and_lifecycle
pub unsafe extern "C" fn rt_outcome_free(outcome: *mut OutcomeHeader) {
    if outcome.is_null() {
        return;
    }
    // SAFETY: Caller guarantees `outcome` is a live allocation from `rt_outcome_new`.
    // KANI: proof_arc_outcome_layout_and_lifecycle
    let payload_size = unsafe { (*outcome).payload_size };
    let Some(layout) = outcome_layout(payload_size) else {
        eprintln!("finch runtime trap: outcome allocation size overflow");
        std::process::abort();
    };
    if COUNTING {
        let prev = LIVE_OUTCOMES.fetch_sub(1, Ordering::Release);
        debug_assert!(prev > 0, "outcome free underflow");
    }
    // SAFETY: `outcome` was allocated with `outcome_layout(payload_size)` via
    // the global allocator and is no longer accessed after this call.
    // KANI: proof_arc_outcome_layout_and_lifecycle
    unsafe {
        dealloc(outcome.cast::<u8>(), layout);
    }
}
