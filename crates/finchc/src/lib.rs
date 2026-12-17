//! Finch native compiler driver library.
//!
//! Populated in Wave 3 by the CLI driver worker.

pub use finch_abi::SupportedTarget;
pub use finch_diagnostics::{DiagnosticBag, SourceMap};

/// Returns the version banner for `finchc`.
pub fn version_string() -> &'static str {
    concat!("finchc ", env!("CARGO_PKG_VERSION"))
}
