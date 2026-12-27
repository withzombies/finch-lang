//! The Finch compiler driver (`finchc`) for one file or one package.
//!
//! It checks, lints, builds, runs and tests Finch source, runs the examples
//! in documentation (`doctest`), interprets MIR and prints each stage of the
//! pipeline (`dump-ast`, `dump-hir`, `dump-mir`, `dump-clif`). `finchc new`
//! and `finchc init` write a starting package. Workspaces and dependencies
//! go through `finch`, which calls this crate for each package.

/// Let `?` turn each of these errors into the named variant of `$target`.
#[macro_export]
macro_rules! wrap_errors {
    ($target:ident { $($variant:ident($error:ty),)+ }) => {
        $(impl From<$error> for $target {
            fn from(error: $error) -> Self {
                Self::$variant(error.into())
            }
        })+
    };
}

pub mod args;
pub mod backend;
pub mod cli;
pub mod doctest;
pub mod driver;
mod dump;
pub mod fsutil;
pub mod hash_seed;
pub mod interpret;
pub mod live;
pub mod native_libraries;
pub mod project;
pub mod runtime_locator;
pub mod scaffold;
mod stdlib_docs;
pub mod testing;

#[cfg(any(kani, feature = "kani-check"))]
mod kani_proofs;

pub use doctest::extract_markdown_doctests;
pub use driver::DriverError;
pub use finch_bindgen::ResolvedRustDep;
pub use finch_diagnostics::ColorMode;
pub use native_libraries::NativeLibraries;
pub use runtime_locator::{
    RUNTIME_SOURCES, RuntimeLocateError, RuntimeSearchConfig, locate_runtime_lib,
};

/// Returns the version banner for `finchc`.
pub fn version_string() -> &'static str {
    static BANNER: std::sync::LazyLock<String> =
        std::sync::LazyLock::new(|| format!("finchc {}", finch_abi::TOOLCHAIN_VERSION));
    &BANNER
}
