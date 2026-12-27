//! Finch native compiler CLI and package driver (`finchc`).
//!
//! Combines `swiftc`-style single-file compilation (`finchc build answer.finch -o answer`)
//! with `cargo`-style `finch.toml` package management (`finchc build`, `finchc run`,
//! `finchc check`, `finchc test`, `finchc new`, `finchc init`, and `dump-*`
//! compiler inspection subcommands).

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
