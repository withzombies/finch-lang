// Embedded verbatim in the generated crate. The guard proves numeric bounds.
// Only the caller can establish the underlying allocation and its lifetime.
use super::__finch_slice_guard::{FfiSliceDecision, classify_ffi_slice_parts};

// Empty spans can use a null sentinel. Check the full borrowed range,
// including interior pointers. UTF-8 validation still happens in text.
#[cfg(kani)]
fn readable(ptr: *const u8, len: usize) -> bool {
    len == 0
        || (!ptr.is_null()
            && len <= isize::MAX as usize
            && kani::mem::can_dereference(core::ptr::slice_from_raw_parts(ptr, len)))
}

/// # Safety
/// A nonempty representable span must stay readable and immutable for 'a.
// SAFETY: Called with the argument owner's live byte span.
// KANI: proof_shim_spans
#[cfg_attr(kani, kani::requires(readable(ptr, len)))]
pub(super) unsafe fn bytes<'a>(ptr: *const u8, len: usize) -> &'a [u8] {
    match classify_ffi_slice_parts(ptr.is_null(), len) {
        FfiSliceDecision::Empty => &[],
        FfiSliceDecision::AbortInvalid => std::process::abort(),
        // SAFETY: The guard checks non-null and size. The caller owns the span.
        // KANI: proof_shim_spans
        FfiSliceDecision::ValidNonEmpty => unsafe { core::slice::from_raw_parts(ptr, len) },
    }
}

/// # Safety
/// The same span contract as bytes. Invalid UTF-8 aborts at the boundary.
// SAFETY: The argument owner retains the allocation throughout this borrow.
// KANI: proof_shim_spans
#[cfg_attr(kani, kani::requires(readable(ptr, len)))]
pub(super) unsafe fn text<'a>(ptr: *const u8, len: usize) -> &'a str {
    // SAFETY: The input borrow covers the returned text.
    // KANI: proof_shim_spans
    let span = unsafe { bytes(ptr, len) };
    match core::str::from_utf8(span) {
        Ok(s) => s,
        Err(_) => std::process::abort(),
    }
}
