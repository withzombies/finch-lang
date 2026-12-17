//! Standalone zero-dependency Rust crate demonstrating selected Finch FFI exports
//! (`guide/src/json-and-rust-interop.md#importing-rust-crates-via-finchtoml`).

/// Computes a weighted sum `base + a * 2 + b * 3`.
pub fn weighted_sum(base: i64, a: i64, b: i64) -> i64 {
    base + a * 2 + b * 3
}

/// Opaque Rust accumulator exposed across the C ABI via selected methods.
pub struct Accumulator {
    total: i64,
    count: i64,
}

impl Accumulator {
    /// Creates a new accumulator seeded with `initial`.
    pub fn new(initial: i64) -> Self {
        Self {
            total: initial,
            count: 0,
        }
    }

    /// Adds `value` to the running total and returns the updated total.
    pub fn push(&mut self, value: i64) -> i64 {
        self.total += value;
        self.count += 1;
        self.total
    }

    /// Returns the current accumulated total.
    pub fn total(&self) -> i64 {
        self.total
    }

    /// Intentionally unselected method on an exported opaque handle.
    pub fn internal_count(&self) -> i64 {
        self.count
    }
}

/// Intentionally unselected public function (`guide/src/json-and-rust-interop.md#selected-exports-exports--`):
/// calling `stats.internalDebugMagic()` from Finch must fail `finchc check` before linking.
pub fn internal_debug_magic() -> i64 {
    9001
}

/// Intentionally unsupported generic public function (`guide/src/json-and-rust-interop.md#whole-crate-exports-exports--`):
/// selected exports ignore it, while switching to `exports = "*"` must reject and name it.
pub fn generic_helper<T>(x: T) -> T {
    x
}
