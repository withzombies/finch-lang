//! The check that also returns what the loader read.
//!
//! A linter needs the parsed files next to the typed package. Checking the
//! package and loading it again for the files would parse every file twice.

use finch_diagnostics::DiagnosticBag;

use crate::module_loader::{self, ImportGraph, LoadedPackage, PackageInput};
use crate::{SemaConfig, TypedPackage, analyze_loaded_package, target_env_for};

/// Check a package in the selected graph and keep the loaded package, whose
/// modules hold the parsed files and whose source map the diagnostics name.
///
/// The diagnostics are sorted. For a single module that is a copy of a
/// standard library file they are the one diagnostic that says so, as in
/// [`crate::check_package_for`].
pub fn check_loaded_package_for(
    input: &PackageInput,
    config: SemaConfig,
    graph: ImportGraph,
) -> (LoadedPackage, TypedPackage, DiagnosticBag) {
    let mut bag = DiagnosticBag::new();
    let target_env = target_env_for(config.target);
    let loaded = module_loader::load_package_for(input, target_env, graph, &mut bag);
    let package = analyze_loaded_package(&loaded, &mut bag).into_typed_package();
    bag.sort_deterministic();
    if bag.has_errors()
        && input.modules.len() == 1
        && input.external_modules.is_empty()
        && let Some(problem) = module_loader::copied_stdlib_diagnostic(&loaded, &bag)
    {
        bag = DiagnosticBag::new();
        bag.emit(problem);
    }
    (loaded, package, bag)
}
