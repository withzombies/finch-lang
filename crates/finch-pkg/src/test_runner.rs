//! `finch test`: the `@Test` functions of `src/` and of each `tests/*.finch`.
//! Every suite of a package is compiled before the first one runs, so a
//! filter can never hide an error in a test that it leaves out.

use std::collections::BTreeMap;
use std::fs;

use finch_codegen::{CompiledObject, link_objects, packed_symbols};
use finch_diagnostics::{DiagnosticBag, FileId};
use finch_sema::{ImportGraph, target_env_for};
use finch_syntax::{ast::DeclKind, parse_with_target};
use finchc::DriverError;
use finchc::backend::Product;
use finchc::testing::{Outcome, Tally};

use crate::linker::{
    BuildConfig, BuildError, NativeLibraries, ResolvedRustBinding, assemble_binary_package_input,
    assemble_integration_test_input, assemble_library_package_input, read_source,
    run_sema_reporting,
};
use crate::packed::{self, PackedFolder};
use crate::workspace::{BinTarget, IntegrationTestTarget, PackageInfo, Workspace, WorkspaceError};

/// Options controlling `finch test` execution.
#[derive(Debug, Clone, Default)]
pub struct TestRunOptions {
    pub workers: Option<usize>,
    /// A skipped test fails the run.
    pub deny_skips: bool,
    pub lib_only: bool,
    pub specific_integration_test: Option<String>,
    pub name_filter: Option<String>,
}

/// One test executable.
enum Suite<'a> {
    Library,
    Binary(&'a BinTarget),
    Integration(&'a IntegrationTestTarget),
}

/// A checked suite. `object` is absent if no test in it matches the filter.
struct CompiledSuite {
    label: String,
    executable: String,
    tests: Vec<String>,
    object: Option<CompiledObject>,
    rust_bindings: Vec<ResolvedRustBinding>,
    packed: Vec<PackedFolder>,
}

/// Run the suites of all `selected_packages`. Returns whether that is a success.
pub fn run_workspace_tests(
    ws: &Workspace,
    selected_packages: &[String],
    options: &TestRunOptions,
    config: &BuildConfig,
) -> Result<bool, BuildError> {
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

    let mut session = TestSession {
        options,
        ws,
        config,
        rust_cache: BTreeMap::new(),
        native: NativeLibraries::default(),
    };
    let mut total = Tally::default();
    for (pkg, suites) in packages {
        let compiled = suites
            .iter()
            .map(|suite| session.compile(pkg, suite))
            .collect::<Result<Vec<_>, _>>()?;
        for suite in compiled {
            total.append(session.run(suite)?);
        }
    }
    print!("{}", total.repeated());
    Ok(total.is_ok(options.deny_skips))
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
    let is_test = |kind: &DeclKind| matches!(kind, DeclKind::Func(f) if f.is_test);
    Ok(bag.has_errors() || file.decls.iter().any(|decl| is_test(&decl.kind)))
}

struct TestSession<'a> {
    options: &'a TestRunOptions,
    ws: &'a Workspace,
    config: &'a BuildConfig,
    rust_cache: BTreeMap<String, ResolvedRustBinding>,
    native: NativeLibraries,
}

impl TestSession<'_> {
    /// Check every test of the suite, then generate code for the selected ones.
    fn compile(&mut self, pkg: &PackageInfo, suite: &Suite) -> Result<CompiledSuite, BuildError> {
        let (ws, name) = (self.ws, &pkg.name);
        let cache = &mut self.rust_cache;
        let (label, executable, graph, (input, rust_bindings)) = match suite {
            Suite::Library => (
                format!("unittests src/lib.finch ({name})"),
                format!("{name}_unittests_lib"),
                ImportGraph::Tests,
                assemble_library_package_input(ws, pkg, cache, ImportGraph::Tests)?,
            ),
            Suite::Binary(bin) => {
                let (label, executable, graph) = if pkg.targets.lib.is_none() && bin.is_default_main
                {
                    (
                        format!("unittests src/main.finch ({})", bin.name),
                        format!("{name}_unittests_main"),
                        ImportGraph::Tests,
                    )
                } else {
                    (
                        format!("unittests bin `{}` ({name})", bin.name),
                        format!("{name}_unittests_bin_{}", bin.name),
                        // The library's own suite runs its tests.
                        ImportGraph::RootModuleTests,
                    )
                };
                let input = assemble_binary_package_input(ws, pkg, bin, cache, graph)?;
                (label, executable, graph, input)
            }
            Suite::Integration(test) => (
                format!("tests/{}.finch ({name})", test.name),
                format!("{name}_itest_{}", test.name),
                ImportGraph::Tests,
                assemble_integration_test_input(ws, pkg, test, cache)?,
            ),
        };

        let mut sema = run_sema_reporting(&input, ws.target, graph)?;
        if let Some(filter) = &self.options.name_filter {
            sema.package.filter_tests(filter);
        }
        let tests = sema.package.test_names();
        let object = if tests.is_empty() {
            None
        } else {
            let program = Product::Tests.lower(sema, ws.target, self.config.release)?;
            Some(program.emit()?)
        };
        let packed = match &object {
            Some(object) => packed::pack(ws, &input, &packed_symbols(&object.object_bytes)?)?,
            None => Vec::new(),
        };
        Ok(CompiledSuite {
            packed,
            label,
            executable,
            tests,
            object,
            rust_bindings,
        })
    }

    fn run(&mut self, suite: CompiledSuite) -> Result<Tally, BuildError> {
        println!("     Running {}", suite.label);
        let Some(object) = &suite.object else {
            println!("running 0 tests");
            println!("test result: ok. 0 passed; 0 failed; 0 skipped\n");
            return Ok(Tally::default());
        };

        let deps_dir = self
            .ws
            .target_dir
            .join(self.config.profile_dir_name())
            .join("deps");
        fs::create_dir_all(&deps_dir).map_err(DriverError::io(
            "create deps directory for test binary",
            &deps_dir,
        ))?;
        let options = self.native.link_options(
            self.ws,
            self.config,
            &deps_dir.join(&suite.executable),
            &suite.rust_bindings,
        )?;
        let linked = link_objects(
            &packed::objects(&object.object_bytes, &suite.packed),
            &options,
        )?;

        let tests = &suite.tests;
        println!(
            "running {} test{}",
            tests.len(),
            if tests.len() == 1 { "" } else { "s" }
        );
        let mut tally = Tally::default();
        finchc::testing::run_cases(
            &linked.output_path,
            tests.len(),
            self.options.workers,
            finchc::testing::TestOutput::Capture,
            |batch| {
                let output = batch.output;
                for (name, outcome) in tests.iter().skip(batch.first).zip(batch.outcomes) {
                    match &outcome {
                        Outcome::Passed => println!("test {name} ... ok"),
                        Outcome::Skipped(why) => println!("test {name} ... skipped: {why}"),
                        Outcome::Failed(_) => {
                            println!("test {name} ... FAILED");
                            eprintln!(
                                "{}{}test {name} exited with {}",
                                String::from_utf8_lossy(&output.stdout),
                                String::from_utf8_lossy(&output.stderr),
                                output.status
                            );
                        }
                    }
                    tally.add(name, Some(&suite.label), outcome);
                }
            },
        )
        .map_err(DriverError::io("execute test binary", &linked.output_path))?;
        let denied = self.options.deny_skips && tally.skipped > 0;
        if tally.failed() > 0
            && let Some(note) = finchc::hash_seed::how_to_repeat(object.hash_seed)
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
}
