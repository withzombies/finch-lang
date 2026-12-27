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
pub mod cache;
pub mod cli;
pub mod doctest;
pub mod driver;
pub mod hash_seed;
pub mod interpret;
pub mod live;
pub mod project;
pub mod runtime_locator;
pub mod scaffold;
mod stdlib_docs;
pub mod testing;

#[cfg(any(kani, feature = "kani-check"))]
mod kani_proofs;

pub use cache::{
    CacheError, CacheUpdateReport, CachedLookup, CachedModuleInputs, DEFAULT_CACHE_DIR_NAME,
    DependencyCheckError, InvalidationReason, InvalidationStatus, MetaCache,
    ModuleCacheEntryReport, classify_invalidation, fingerprint_module_input,
};
pub use cli::{
    BuildArgs, CheckArgs, CliError, Command, DoctestArgs, DumpArgs, DumpMirArgs, InitArgs,
    LintArgs, NewArgs, RunArgs, TestArgs, parse_args, render_help,
};
pub use doctest::{
    DoctestBlock, DoctestFailure, DoctestMode, DoctestOptions, DoctestReport, PreparedDoctest,
    check_mdbook_preprocessor_json, discover_markdown_files, extract_markdown_doctests,
    parse_fence_info, prepare_doctest_source, run_doctests, run_mdbook_preprocessor,
    unwrap_hidden_lines,
};
pub use driver::{
    BuildOutcome, CheckOutcome, DriverError, LintOutcome, RunOutcome, build, check, dump_ast,
    dump_clif, dump_hir, dump_mir, format_typed_package_hir, lint, run_captured, run_interactive,
    test_interactive,
};
pub use finch_abi::SupportedTarget;
pub use finch_bindgen::ResolvedRustDep;
pub use finch_diagnostics::{ColorMode, DiagnosticBag, SourceMap};
pub use project::{LoadedProject, ProjectError, ProjectKind, load_project};
pub use runtime_locator::{
    FINCH_ALLOW_OTHER_RUNTIME_ENV, FINCH_RT_LIB_ENV, RUNTIME_LIB_NAME, RUNTIME_SOURCES,
    RuntimeLocateError, RuntimeSearchConfig, find_finch_workspace_root, locate_runtime_lib,
};
pub use scaffold::{ScaffoldError, ScaffoldOutcome, create_new_package, init_existing_package};

/// Returns the version banner for `finchc`.
pub fn version_string() -> &'static str {
    static BANNER: std::sync::LazyLock<String> =
        std::sync::LazyLock::new(|| format!("finchc {}", finch_abi::TOOLCHAIN_VERSION));
    &BANNER
}
