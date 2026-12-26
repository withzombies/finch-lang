//! What a generated test program and its runtime tell each other about a case.

/// The answer of `rt_test_case_end`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(i64)]
pub enum Verdict {
    Passed = 0,
    Failed = 1,
    /// Something outside of the case cancelled the whole program.
    Interrupted = 2,
}
