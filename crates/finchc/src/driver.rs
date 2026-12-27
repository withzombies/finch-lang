//! End-to-end Finch compiler pipeline orchestrator (`check`, `build`, `run`,
//! `test`, `dump-ast`, `dump-hir`, `dump-mir`, `dump-clif`).
//!
//! Pipeline stages (`guide/src/json-and-rust-interop.md#importing-rust-crates-via-finchtoml`, `guide/src/getting-started.md#running-single-file-scripts-with-finchc`; compiler architecture in historical design archive `book/compiler.md` and `book/plan.md`):
//! 1. Target validation (`SupportedTarget`) upfront.
//! 2. Project loading & `finch-bindgen` summary generation (`[rust.*]`).
//! 3. `finch_sema::check_package` (halts immediately on error without emitting
//!    or linking any object!).
//! 4. `finch_mir::lower_typed_package` (`LowerOptions { debug_assertions: !release,
//!    optimize: release, test_mode }`).
//! 5. `finch_codegen::compile_verified` -> native Mach-O / ELF object.
//! 6. `runtime_locator` + `finch-bindgen::build_generated_wrapper_staticlib` ->
//!    `finch_codegen::link_objects`.

mod build;
mod error;
mod lint;

use std::path::Path;

use finch_abi::SupportedTarget;
use finch_sema::{ImportGraph, SemaConfig, SemaOutput, check_package_for};

pub use self::build::{
    BuildOutcome, build, link, render_warnings, report_warnings, run_interactive, test_interactive,
};
pub use self::error::DriverError;
pub use self::lint::{
    LintOutcome, apply_lint_allow_args, apply_or_preview_lint_fixes, check_and_lint_retaining_asts,
    lint, unknown_lint_rule,
};
use crate::cli::CheckArgs;
pub use crate::dump::{dump, dump_ast, dump_clif, dump_hir, dump_mir};
use crate::project::{LoadedProject, ProjectKind, load_project};

/// Result of running `finchc check`.
#[derive(Debug)]
pub struct CheckOutcome {
    pub target: SupportedTarget,
    pub package_name: String,
    pub sema: SemaOutput,
}

/// Runs front-end parsing, `finch-bindgen` summary checking, and full `finch-sema`
/// analysis without emitting objects or invoking the linker (`finchc check`).
pub fn check(args: &CheckArgs) -> Result<CheckOutcome, DriverError> {
    check_path(args.path.as_deref(), args.target.as_deref())
}

/// Check the file or package at `path`, or the current directory.
pub(crate) fn check_path(
    path: Option<&Path>,
    target: Option<&str>,
) -> Result<CheckOutcome, DriverError> {
    let project = load_project(path, target)?;
    // A direct file check includes the file's inline examples and tests.
    let graph = if project.kind == ProjectKind::SingleFile {
        ImportGraph::Tests
    } else {
        ImportGraph::Production
    };
    check_loaded_project(&project, graph)
}

/// Check every module of a loaded project, its path dependencies included.
pub(crate) fn check_loaded_project(
    project: &LoadedProject,
    graph: ImportGraph,
) -> Result<CheckOutcome, DriverError> {
    let config = SemaConfig {
        target: project.target,
    };
    Ok(CheckOutcome {
        target: project.target,
        package_name: project.package_input.package_name.clone(),
        sema: require_ok(check_package_for(&project.package_input, config, graph))?,
    })
}

/// The checked package, or its diagnostics as the error of the command.
/// Warnings stay in the output for the caller to print.
pub fn require_ok(sema: SemaOutput) -> Result<SemaOutput, DriverError> {
    if sema.is_ok() {
        return Ok(sema);
    }
    Err(DriverError::Diagnostics {
        source_map: sema.source_map,
        diagnostics: sema.diagnostics,
    })
}
