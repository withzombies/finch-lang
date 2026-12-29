//! `finch test`: the `@Test` functions of `src/` and of each `tests/*.finch`.
//! Every suite of a package is compiled before the first one runs, so a
//! filter can never hide an error in a test that it leaves out. A suite that did
//! not change since the last command is not compiled again.

mod changed_lines;
pub mod coverage;
pub mod fuzz;
pub mod mutate;
mod project;
mod saved;
mod suites;
mod text;

use std::path::Path;

use finch_diagnostics::{DiagnosticBag, FileId};
use finch_sema::target_env_for;
use finch_syntax::{ast::DeclKind, parse_with_target};
use finchc::DriverError;
use finchc::live::ScopedDir;
use finchc::testing::{RunOptions, Tally, run_cases};

use crate::linker::fingerprint::Extra;
use crate::linker::{BuildConfig, BuildError, read_source};
use crate::workspace::{BinTarget, IntegrationTestTarget, PackageInfo, Workspace, WorkspaceError};
use coverage::{CoverageOptions, PackageCoverage};
use suites::{BuiltSuite, Suites};

/// Options controlling `finch test` execution.
#[derive(Debug, Clone, Default)]
pub struct TestRunOptions {
    pub run: RunOptions,
    pub lib_only: bool,
    pub specific_integration_test: Option<String>,
    /// Parts of the names of the tests to run, or none for all of them.
    pub name_filters: Vec<String>,
    /// Show which code no test reaches.
    pub coverage: Option<CoverageOptions>,
}

/// One test executable.
enum Suite<'a> {
    Library,
    Binary(&'a BinTarget),
    Integration(&'a IntegrationTestTarget),
}

/// Run the suites of all `selected_packages`. Returns whether that is a success.
pub fn run_workspace_tests(
    ws: &Workspace,
    selected_packages: &[String],
    options: &TestRunOptions,
    config: &BuildConfig,
) -> Result<bool, BuildError> {
    let (total, packages) = run_suites(ws, selected_packages, options, config)?;
    print!("{}", total.repeated());
    let mut is_ok = total.is_ok(options.run.deny_skips);
    if let Some(coverage) = &options.coverage {
        if total.failed() > 0 {
            println!();
        }
        print!("{}", coverage::list(&packages, coverage, total.failed()));
        if let Some(path) = &coverage.lcov {
            coverage::write_lcov(&packages, ws, &coverage.cwd.join(path))?;
        }
        is_ok &= !coverage.deny_untested || coverage::is_complete(&packages);
    }
    Ok(is_ok)
}

/// Run the suites and count for each place of the packages which tests come to
/// it, if the options ask for that.
pub fn run_suites(
    ws: &Workspace,
    selected_packages: &[String],
    options: &TestRunOptions,
    config: &BuildConfig,
) -> Result<(Tally, Vec<PackageCoverage>), BuildError> {
    let packages = find_suites(ws, selected_packages, options)?;
    let folder = ScopedDir::create()?;
    let mut builds = Suites::new(ws, config, &options.name_filters, options.run.jobs)?;
    if options.coverage.is_some() {
        builds = builds.with(Extra::Marks);
    }
    let mut total = Tally::default();
    let mut covered = Vec::new();
    let changed = options.coverage.as_ref();
    let changed = changed.and_then(|coverage| coverage.changed.as_deref());
    // A branch that does not exist is an error before the tests run.
    let packages = packages.into_iter().map(|(pkg, suites)| {
        let lines = changed.map(|branch| changed_lines::since(branch, &pkg.manifest_dir));
        Ok((pkg, suites, lines.transpose()?))
    });
    let packages = packages.collect::<Result<Vec<_>, BuildError>>()?;
    for (pkg, suites, lines) in packages {
        let mut package = PackageCoverage::new(pkg.name.clone(), lines);
        for suite in builds.build(pkg, &suites)? {
            package.hold(&suite.about.places);
            total.append(run(&suite, &folder, &options.run, &mut package)?);
        }
        // Who names a part of the package asks about that part.
        if !options.lib_only && options.specific_integration_test.is_none() {
            package.hold_binaries(ws, pkg)?;
        }
        covered.push(package);
    }
    Ok((total, covered))
}

/// The suites of all `selected_packages` that the options ask for.
fn find_suites<'a>(
    ws: &'a Workspace,
    selected_packages: &[String],
    options: &TestRunOptions,
) -> Result<Vec<(&'a PackageInfo, Vec<Suite<'a>>)>, BuildError> {
    let mut packages = Vec::new();
    for name in selected_packages {
        let pkg = ws.package(name)?;
        let suites = select_suites(ws, pkg, options)?;
        if options.specific_integration_test.is_none() || !suites.is_empty() {
            packages.push((pkg, suites));
        }
    }
    if packages.is_empty()
        && let Some(suite) = &options.specific_integration_test
    {
        let available = selected_packages
            .iter()
            .filter_map(|p| ws.packages.get(p))
            .flat_map(|p| p.targets.integration_tests.iter().map(|t| t.name.clone()))
            .collect();
        return Err(BuildError::Workspace(WorkspaceError::UnknownBinary {
            package: selected_packages.join(", "),
            bin_name: format!("test:{suite}"),
            available,
        }));
    }
    Ok(packages)
}

fn select_suites<'a>(
    ws: &Workspace,
    pkg: &'a PackageInfo,
    options: &TestRunOptions,
) -> Result<Vec<Suite<'a>>, BuildError> {
    let targets = &pkg.targets;
    if let Some(name) = &options.specific_integration_test {
        let suite = targets.integration_tests.iter().find(|t| &t.name == name);
        return Ok(suite.map(Suite::Integration).into_iter().collect());
    }
    let mut suites = Vec::new();
    if targets.lib.is_some() {
        suites.push(Suite::Library);
    }
    if !options.lib_only {
        for bin in &targets.bins {
            // Without a library, `main.finch` shares its module with the rest of `src/`.
            let owns_sources = targets.lib.is_none() && bin.is_default_main;
            if owns_sources || may_declare_tests(ws, bin)? {
                suites.push(Suite::Binary(bin));
            }
        }
        suites.extend(targets.integration_tests.iter().map(Suite::Integration));
    }
    Ok(suites)
}

/// Most programs have no tests of their own and need no suite. A file that
/// does not parse may be hiding one, so its errors are reported.
fn may_declare_tests(ws: &Workspace, bin: &BinTarget) -> Result<bool, BuildError> {
    let source = read_source(&bin.path, "read binary source")?;
    let mut bag = DiagnosticBag::new();
    let file = parse_with_target(FileId::new(0), &source, target_env_for(ws.target), &mut bag);
    let is_test = |kind: &DeclKind| matches!(kind, DeclKind::Func(f) if f.is_test());
    Ok(bag.has_errors() || file.decls.iter().any(|decl| is_test(&decl.kind)))
}

/// `folder` is for the files of every case.
fn run(
    suite: &BuiltSuite,
    folder: &ScopedDir,
    options: &RunOptions,
    coverage: &mut PackageCoverage,
) -> Result<Tally, BuildError> {
    println!("     Running {}", suite.label);
    let tests = &suite.about.tests;
    if tests.is_empty() {
        println!("running 0 tests");
        println!("test result: ok. 0 passed; 0 failed; 0 skipped\n");
        return Ok(Tally::default());
    }
    // Without a program there are only saved failures of tests that are gone.
    let program = suite.program.as_deref().unwrap_or(Path::new(""));
    println!(
        "running {} test{}",
        tests.len(),
        if tests.len() == 1 { "" } else { "s" }
    );
    let mut tally = Tally::default();
    run_cases(program, folder, tests, options, |case| {
        coverage.count(&suite.about.places, &case.reached);
        tally.report(Some(&suite.label), case)
    })
    .map_err(DriverError::io("execute test binary", program))?;
    let denied = options.deny_skips && tally.skipped > 0;
    if tally.failed() > 0
        && let Some(note) = finchc::hash_seed::how_to_repeat(suite.about.hash_seed)
    {
        eprintln!("{note}");
    }
    println!(
        "test result: {}. {} passed; {} failed; {} skipped{}\n",
        if tally.is_ok(denied) { "ok" } else { "FAILED" },
        tally.passed,
        tally.failed(),
        tally.skipped,
        if denied {
            ", which --deny-skips refuses"
        } else {
            ""
        },
    );
    Ok(tally)
}
