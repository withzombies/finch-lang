// Embedded verbatim in generated wrappers and compiled directly by Kani.
/// Classification of an incoming C-ABI `(ptr, len)` byte/string span.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FfiSliceDecision {
    /// `len == 0`: return `&[]` immediately without inspecting or dereferencing `ptr`.
    Empty,
    /// `len > 0` and `ptr` is non-null and `len <= isize::MAX as usize`:
    /// safe to pass to `core::slice::from_raw_parts` given caller span validity.
    ValidNonEmpty,
    /// `len > 0` with `ptr.is_null()` or `len > isize::MAX as usize`: must abort.
    AbortInvalid,
}

/// Evaluates the exact `(ptr, len)` guard predicate emitted into `__finch_bytes_from_parts`.
#[cfg_attr(kani, kani::ensures(|choice: &FfiSliceDecision| span_matches(*choice, ptr_is_null, len)))]
pub const fn classify_ffi_slice_parts(ptr_is_null: bool, len: usize) -> FfiSliceDecision {
    if len == 0 {
        FfiSliceDecision::Empty
    } else if ptr_is_null || len > isize::MAX as usize {
        FfiSliceDecision::AbortInvalid
    } else {
        FfiSliceDecision::ValidNonEmpty
    }
}

// This specifies the numeric decision only. A nonempty pointer must
// still designate an initialized allocation for the duration of the call.
#[cfg(kani)]
fn span_matches(choice: FfiSliceDecision, null: bool, len: usize) -> bool {
    match choice {
        FfiSliceDecision::Empty => len == 0,
        FfiSliceDecision::ValidNonEmpty => !null && len != 0 && isize::try_from(len).is_ok(),
        FfiSliceDecision::AbortInvalid => len != 0 && (null || isize::try_from(len).is_err()),
    }
}
