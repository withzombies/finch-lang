//! Intentional Finch language-specified fatal traps.
//!
//! Every panicking trap in `finch-rt` is isolated in this module so that the
//! rest of the runtime stays strictly panic-free (`clippy::panic = "deny"`,
//! `clippy::unwrap_used = "deny"`, `clippy::expect_used = "deny"`).

/// Traps on checked `Atomic<Int>` signed 64-bit integer overflow without
/// storing a wrapped value.
// INTENTIONAL FINCH TRAP: checked Atomic<Int> signed 64-bit arithmetic overflow
// traps without storing a wrapped value (guide/src/enums-and-matching.md, guide/src/stdlib/sync.md#atomicint).
#[cold]
#[inline(never)]
#[allow(clippy::panic)]
pub(crate) fn trap_atomic_overflow(op: &str, current: i64, delta: i64) -> ! {
    panic!("finch Atomic<Int>.{op} overflow: {current} + {delta}")
}
