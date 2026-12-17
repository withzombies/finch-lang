//! Semantic analysis, module resolution, type and trait checking, synthesis,
//! isolation checking, exit-action verification, and `.meta` summaries for Finch.
//!
//! Populated in Wave 2 by the semantic analysis workers.

pub use finch_abi::SupportedTarget;
pub use finch_diagnostics::{Diagnostic, DiagnosticBag, Span};
