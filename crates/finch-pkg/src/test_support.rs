//! `tests/support/`: what the files directly in `tests/` share.
//!
//! Each of those files is a program of its own. They all get the folder as the
//! module `support`, with its folders as modules below it. It belongs to the
//! package of the program, so both follow the rules of one package.

use finch_diagnostics::{Diagnostic, DiagnosticBag, codes};
use finch_sema::{ModuleInput, SemaOutput};
use finchc::DriverError;

use crate::linker::BuildError;
use crate::workspace::{PackageInfo, WorkspaceError, load_module_folder};

const NAME: &str = "support";

/// The shared modules, as part of `package`.
pub(crate) fn modules(pkg: &PackageInfo, package: &str) -> Result<Vec<ModuleInput>, BuildError> {
    let folder = pkg.manifest_dir.join("tests").join(NAME);
    if !folder.is_dir() {
        return Ok(Vec::new());
    }
    let modules = load_module_folder(&folder, NAME, package)?;
    let is_taken = pkg.name == NAME
        || pkg.dependencies.contains_key(NAME)
        || pkg.dev_dependencies.contains_key(NAME);
    if is_taken && !modules.is_empty() {
        return Err(WorkspaceError::TestSupportNameTaken {
            manifest_path: pkg.manifest_path.clone(),
            folder,
        }
        .into());
    }
    Ok(modules)
}

/// A test in the folder would run once for each file in `tests/`, or not at
/// all without one.
pub(crate) fn refuse_tests(sema: &SemaOutput) -> Result<(), BuildError> {
    let below = format!("{NAME}.");
    let is_shared = |name: &str| name == NAME || name.starts_with(&below);
    let modules = sema.package.modules.values();
    let shared = modules.filter(|module| is_shared(&module.name));
    let mut diagnostics = DiagnosticBag::new();
    for test in shared.flat_map(|module| &module.functions) {
        if test.is_test {
            diagnostics.emit(
                Diagnostic::error("a test cannot stand in `tests/support/`")
                    .with_code(codes::E0239)
                    .with_primary_label(test.span, "every file in `tests/` would run it again")
                    .with_help("move it to a file directly in `tests/`"),
            );
        }
    }
    if diagnostics.has_errors() {
        return Err(BuildError::Driver(DriverError::Diagnostics {
            source_map: sema.source_map.clone(),
            diagnostics,
        }));
    }
    Ok(())
}
