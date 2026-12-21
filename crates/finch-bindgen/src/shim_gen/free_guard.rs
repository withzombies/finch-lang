// Embedded verbatim in generated wrappers and compiled directly by Kani.
/// Classification of an incoming C-ABI `(ptr, len, cap)` buffer passed to `free_buf`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FreeBufDecision {
    /// `cap == 0 || ptr.is_null()`: no allocation to release; return immediately.
    NoOp,
    /// Non-null, `cap > 0`, `len <= cap`, and `cap <= isize::MAX as usize`:
    /// satisfies `Vec::from_raw_parts` numeric/null invariants.
    FreeVec,
    /// `len > cap` or `cap > isize::MAX as usize`: violates `Vec::from_raw_parts`; must abort.
    AbortInvalid,
}

/// Evaluates the exact `(ptr, len, cap)` guard predicate emitted into `free_buf`.
pub const fn classify_free_buf_args(ptr_is_null: bool, len: usize, cap: usize) -> FreeBufDecision {
    if cap == 0 || ptr_is_null {
        FreeBufDecision::NoOp
    } else if len > cap || cap > isize::MAX as usize {
        FreeBufDecision::AbortInvalid
    } else {
        FreeBufDecision::FreeVec
    }
}
