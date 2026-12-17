//! Typed HIR (`finch_sema::TypedPackage`) to verified MIR (`MirModule`) lowering contract.
//!
//! Populated in Wave 2.5 by the `mir-lower` worker while `driver-cli` builds against
//! this stable entry signature in parallel.

use finch_diagnostics::{Diagnostic, DiagnosticBag};
use finch_sema::TypedPackage;

use crate::MirModule;

/// Configuration flags controlling HIR-to-MIR lowering and optimization passes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LowerOptions {
    /// Emit `assert` checks (in addition to always-checked `precondition` and arithmetic).
    pub debug_assertions: bool,
    /// Run MIR optimization passes (such as cursor SROA and last-use move elision).
    pub optimize: bool,
    /// Generate `@Test` harness entry point instead of user `main()`.
    pub test_mode: bool,
}

impl Default for LowerOptions {
    fn default() -> Self {
        Self {
            debug_assertions: true,
            optimize: true,
            test_mode: false,
        }
    }
}

/// Lowers a type-checked [`TypedPackage`] into a verified [`MirModule`].
pub fn lower_typed_package(
    _package: &TypedPackage,
    _options: &LowerOptions,
) -> Result<MirModule, DiagnosticBag> {
    let mut bag = DiagnosticBag::new();
    bag.emit(Diagnostic::error(
        "HIR-to-MIR lowering is not yet implemented",
    ));
    Err(bag)
}
