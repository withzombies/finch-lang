//! Intentional Finch language-specified fatal traps.
//!
//! Every panicking trap in `finch-rt` is isolated in this module so that the
//! rest of the runtime stays strictly panic-free (`clippy::panic = "deny"`,
//! `clippy::unwrap_used = "deny"`, `clippy::expect_used = "deny"`).

/// No allocation or unwinding may follow an impossible checked field size.
#[cold]
#[inline(never)]
pub(crate) fn format_size() -> ! {
    eprintln!("finch precondition failed: f-string field size is out of range");
    std::process::abort();
}

/// A UTF-8 view uses the same bounds contract as an array.
#[cold]
#[inline(never)]
pub(crate) fn string_index(index: i64, len: usize) -> ! {
    eprintln!("finch runtime trap: UTF-8 index {index} out of bounds for length {len}");
    std::process::abort();
}

/// A semaphore cannot start empty and act as a signal between tasks.
#[cold]
#[inline(never)]
pub(crate) fn semaphore_without_permits() -> ! {
    eprintln!(
        "finch runtime trap: Semaphore needs at least one permit. To signal another task, cancel a tasks.Cancellation"
    );
    std::process::abort();
}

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

/// A mismatched actor entry/exit would expose isolated state. Never continue
/// or unwind across the generated C ABI after detecting a broken pairing.
#[cold]
#[inline(never)]
pub(crate) fn actor_invariant(reason: &str) -> ! {
    eprintln!("finch runtime trap: actor turn invariant violated: {reason}");
    std::process::abort();
}

/// Confirmed actor wait cycles are fatal programming errors. The runtime
/// never transfers the turn to break a deadlock or unwinds across a C ABI.
#[cold]
#[inline(never)]
pub(crate) fn actor_deadlock(edges: impl Iterator<Item = String>) -> ! {
    eprintln!("finch runtime trap: actor deadlock (confirmed wait cycle)");
    for edge in edges {
        eprintln!("  {edge}");
    }
    std::process::abort();
}
