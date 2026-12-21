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
#[cfg_attr(kani, kani::ensures(|choice: &FreeBufDecision| storage_matches(*choice, ptr_is_null, len, cap)))]
pub const fn classify_free_buf_args(ptr_is_null: bool, len: usize, cap: usize) -> FreeBufDecision {
    if cap == 0 || ptr_is_null {
        FreeBufDecision::NoOp
    } else if len > cap || cap > isize::MAX as usize {
        FreeBufDecision::AbortInvalid
    } else {
        FreeBufDecision::FreeVec
    }
}

// FreeVec permits empty buffers with storage. Allocator identity, the
// original capacity and the single return of ownership remain ABI obligations.
#[cfg(kani)]
fn storage_matches(choice: FreeBufDecision, null: bool, len: usize, cap: usize) -> bool {
    let stored = cap != 0 && !null;
    let fits = len <= cap && isize::try_from(cap).is_ok();
    match choice {
        FreeBufDecision::NoOp => !stored,
        FreeBufDecision::FreeVec => stored && fits,
        FreeBufDecision::AbortInvalid => stored && !fits,
    }
}
