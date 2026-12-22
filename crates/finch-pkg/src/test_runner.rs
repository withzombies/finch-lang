//! Scoped per-package Finch test runner (`finch test`) supporting:
//! - Unit `@Test` functions in `src/**/*.finch`
//! - External integration tests in `tests/*.finch` (compiled as a separate package
//!   to enforce `pub` API boundaries, with `[dev-dependencies]` linked!)
//! - Declaration filtering that preserves byte offsets in `SourceMap` and keeps
//!   test imports available to every matching inline test across the module.

use std::collections::BTreeMap;
use std::fs;

use finch_codegen::link_executable;
use finch_diagnostics::{DiagnosticBag, FileId};
use finch_sema::target_env_for;
use finch_sema::{ImportGraph, ModuleInput, PackageInput};
use finch_syntax::{TargetEnv, ast::DeclKind, parse_with_target};
use finchc::backend::Product;

use crate::linker::{
    BuildConfig, BuildError, DepCollector, NativeLibraries, ResolvedRustBinding, run_sema_reporting,
};
use crate::workspace::{
    PackageInfo, Workspace, WorkspaceError, load_library_modules, load_pure_main_modules,
};

/// Options controlling `finch test` execution.
#[derive(Debug, Clone, Default)]
pub struct TestRunOptions {
    pub workers: Option<usize>,
    pub lib_only: bool,
    pub specific_integration_test: Option<String>,
    pub name_filter: Option<String>,
}

/// Summary of one executed test binary / suite.
#[derive(Debug, Clone)]
pub struct SuiteResult {
    pub package_name: String,
    pub label: String,
    pub matched_tests: Vec<String>,
    pub passed: usize,
    pub failed: usize,
    pub stdout: String,
    pub stderr: String,
}

/// Aggregated result of a `finch test` run across all selected packages and suites.
#[derive(Debug, Clone, Default)]
pub struct TestSummary {
    pub suites: Vec<SuiteResult>,
    pub total_passed: usize,
    pub total_failed: usize,
}

impl TestSummary {
    /// Returns `true` when every executed test suite succeeded.
    pub const fn all_passed(&self) -> bool {
        self.total_failed == 0
    }
}

/// Mode controlling how `@Test` attributes are stripped/filtered in a source file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TestStripMode<'a> {
    /// Blank every test declaration, including its attribute.
    StripAll,
    /// Keep all `@Test` attributes.
    KeepAll,
    /// Keep only `@Test` functions whose name contains `substring`.
    Filter(&'a str),
}

/// Result of scanning and optionally blanking test declarations in one `.finch` file.
#[derive(Debug, Clone)]
pub struct FilteredSource {
    /// Source text with non-selected declarations replaced by ASCII spaces,
    /// preserving exact byte offsets and line/column numbers.
    pub source: String,
    /// Names of `@Test` functions that remain active.
    pub kept_tests: Vec<String>,
}

/// Select test declarations for the host target. Blanking just the attribute
/// would turn private imports and skipped tests into production declarations.
pub fn filter_test_attributes(source: &str, mode: TestStripMode<'_>) -> FilteredSource {
    filter_tests_for_target(source, mode, TargetEnv::host())
}

fn filter_tests_for_target(
    source: &str,
    mode: TestStripMode<'_>,
    target: TargetEnv<'_>,
) -> FilteredSource {
    let mut bag = DiagnosticBag::new();
    let ast = parse_with_target(FileId::new(0), source, target, &mut bag);
    let mut bytes = source.as_bytes().to_vec();
    let mut kept_tests = Vec::new();
    for decl in &ast.decls {
        let drop = match &decl.kind {
            DeclKind::Import(imp) if imp.is_test => mode == TestStripMode::StripAll,
            DeclKind::Func(func) if func.is_test => {
                let include = |name: &str| match mode {
                    TestStripMode::StripAll => false,
                    TestStripMode::KeepAll => true,
                    TestStripMode::Filter(pattern) => name.contains(pattern),
                };
                let before = kept_tests.len();
                if func.test_cases.is_empty() && include(&func.name.name) {
                    kept_tests.push(func.name.name.clone());
                }
                kept_tests.extend(
                    func.test_cases
                        .iter()
                        .filter(|row| include(&row.name))
                        .map(|row| row.name.clone()),
                );
                before == kept_tests.len()
            }
            _ => false,
        };
        // Leave malformed source untouched for the normal diagnostic pass.
        if drop
            && !bag.has_errors()
            && let Some(slice) = bytes.get_mut(
                comments_above(source, decl.span.start.to_usize())..decl.span.end.to_usize(),
            )
        {
            for byte in slice {
                if !matches!(*byte, b'\n' | b'\r') {
                    *byte = b' ';
                }
            }
        }
    }
    FilteredSource {
        source: String::from_utf8(bytes).unwrap_or_else(|_| source.to_string()),
        kept_tests,
    }
}

/// Start of the comment lines directly above `start`. A declaration's span
/// omits its `///` lines. Left behind, they would document the next
/// declaration or stand alone at the end of the file, which is an error.
fn comments_above(source: &str, start: usize) -> usize {
    let mut at = start;
    let mut lines = source.get(..start).unwrap_or_default();
    while let Some(line) = lines.split_inclusive('\n').next_back() {
        let text = line.trim();
        if !(text.is_empty() || text.starts_with("//")) {
            break;
        }
        lines = &lines[..lines.len() - line.len()];
        if !text.is_empty() {
            at = lines.len();
        }
    }
    at
}

fn filter_tests_in_modules(
    modules: &mut [ModuleInput],
    mode: TestStripMode<'_>,
    target: TargetEnv<'_>,
) -> Vec<String> {
    let mut kept = Vec::new();
    for module in modules {
        for (_name, source) in &mut module.files {
            let filtered = filter_tests_for_target(source, mode, target);
            *source = filtered.source;
            kept.extend(filtered.kept_tests);
        }
    }
    kept
}

/// Executes scoped unit tests and integration tests (`tests/*.finch`) for all `selected_packages`.
pub fn run_workspace_tests(
    ws: &Workspace,
    selected_packages: &[String],
    options: &TestRunOptions,
    config: &BuildConfig,
) -> Result<TestSummary, BuildError> {
    let mut runner = TestRunnerSession {
        options,
        ws,
        config,
        rust_cache: BTreeMap::new(),
        native: NativeLibraries::default(),
        summary: TestSummary::default(),
    };

    if let Some(target_suite) = &options.specific_integration_test {
        let mut matched_any = false;
        for pkg_name in selected_packages {
            let pkg = ws.package(pkg_name)?;
            if let Some(suite) = pkg
                .targets
                .integration_tests
                .iter()
                .find(|t| &t.name == target_suite)
            {
                runner.run_integration_suite(pkg, suite, options.name_filter.as_deref())?;
                matched_any = true;
            }
        }
        if !matched_any {
            let available: Vec<String> = selected_packages
                .iter()
                .filter_map(|p| ws.packages.get(p))
                .flat_map(|p| p.targets.integration_tests.iter().map(|t| t.name.clone()))
                .collect();
            return Err(BuildError::Workspace(WorkspaceError::UnknownBinary {
                package: selected_packages.join(", "),
                bin_name: format!("test:{target_suite}"),
                available,
            }));
        }
        return Ok(runner.summary);
    }

    for pkg_name in selected_packages {
        let pkg = ws.package(pkg_name)?;

        // 1. Unit tests in library target (if present).
        if pkg.targets.lib.is_some() {
            runner.run_lib_unit_tests(pkg, options.name_filter.as_deref())?;
        }

        // 2. Unit tests in binaries (unless `--lib`).
        if !options.lib_only {
            if pkg.targets.lib.is_none() {
                if let Some(main_bin) = pkg.targets.bins.iter().find(|b| b.is_default_main) {
                    runner.run_pure_main_unit_tests(
                        pkg,
                        &main_bin.name,
                        options.name_filter.as_deref(),
                    )?;
                }
                for bin in pkg.targets.bins.iter().filter(|b| !b.is_default_main) {
                    runner.run_bin_unit_tests_if_present(
                        pkg,
                        bin,
                        options.name_filter.as_deref(),
                    )?;
                }
            } else {
                for bin in &pkg.targets.bins {
                    runner.run_bin_unit_tests_if_present(
                        pkg,
                        bin,
                        options.name_filter.as_deref(),
                    )?;
                }
            }

            // 3. Integration test suites under `tests/*.finch`.
            for suite in &pkg.targets.integration_tests {
                runner.run_integration_suite(pkg, suite, options.name_filter.as_deref())?;
            }
        }
    }

    Ok(runner.summary)
}

struct TestRunnerSession<'a> {
    options: &'a TestRunOptions,
    ws: &'a Workspace,
    config: &'a BuildConfig,
    rust_cache: BTreeMap<String, ResolvedRustBinding>,
    native: NativeLibraries,
    summary: TestSummary,
}

impl<'a> TestRunnerSession<'a> {
    fn run_lib_unit_tests(
        &mut self,
        pkg: &PackageInfo,
        filter: Option<&str>,
    ) -> Result<(), BuildError> {
        let mut own_mods = load_library_modules(pkg, &pkg.name)?;
        let kept_tests = filter_tests_in_modules(
            &mut own_mods,
            filter.map_or(TestStripMode::KeepAll, TestStripMode::Filter),
            target_env_for(self.ws.target),
        );

        let mut collector = DepCollector::new(&mut self.rust_cache);
        collector.collect_package_rust_deps(pkg, self.ws.target)?;
        collector.collect_transitive_deps(self.ws, pkg, true)?;

        let mut modules = own_mods;
        modules.extend(collector.dep_modules);
        let rust_bindings = collector.rust_bindings;
        let external_modules = collector.external_modules;
        let input = PackageInput {
            package_name: pkg.name.clone(),
            root_module_name: pkg.name.clone(),
            modules,
            external_modules,
        };

        let label = format!("unittests src/lib.finch ({})", pkg.name);
        let bin_name = format!("{}_unittests_lib", pkg.name);
        self.execute_test_package(
            &pkg.name,
            &label,
            &bin_name,
            &input,
            &rust_bindings,
            kept_tests,
        )
    }

    fn run_pure_main_unit_tests(
        &mut self,
        pkg: &PackageInfo,
        bin_display: &str,
        filter: Option<&str>,
    ) -> Result<(), BuildError> {
        let mut own_mods = load_pure_main_modules(pkg)?;
        let kept_tests = filter_tests_in_modules(
            &mut own_mods,
            filter.map_or(TestStripMode::KeepAll, TestStripMode::Filter),
            target_env_for(self.ws.target),
        );

        let mut collector = DepCollector::new(&mut self.rust_cache);
        collector.collect_package_rust_deps(pkg, self.ws.target)?;
        collector.collect_transitive_deps(self.ws, pkg, true)?;

        let mut modules = own_mods;
        modules.extend(collector.dep_modules);
        let rust_bindings = collector.rust_bindings;
        let external_modules = collector.external_modules;
        let input = PackageInput {
            package_name: pkg.name.clone(),
            root_module_name: pkg.name.clone(),
            modules,
            external_modules,
        };

        let label = format!("unittests src/main.finch ({bin_display})");
        let bin_name = format!("{}_unittests_main", pkg.name);
        self.execute_test_package(
            &pkg.name,
            &label,
            &bin_name,
            &input,
            &rust_bindings,
            kept_tests,
        )
    }

    fn run_bin_unit_tests_if_present(
        &mut self,
        pkg: &PackageInfo,
        bin: &crate::workspace::BinTarget,
        filter: Option<&str>,
    ) -> Result<(), BuildError> {
        let raw_src = fs::read_to_string(&bin.path).map_err(|source| BuildError::Io {
            action: "read binary source for unit tests",
            path: bin.path.clone(),
            source,
        })?;
        // Only compile a binary test suite if this binary actually declares any `@Test`.
        let all_bin_tests = filter_tests_for_target(
            &raw_src,
            TestStripMode::KeepAll,
            target_env_for(self.ws.target),
        );
        if all_bin_tests.kept_tests.is_empty() {
            return Ok(());
        }

        let mode = match filter {
            Some(pat) => TestStripMode::Filter(pat),
            None => TestStripMode::KeepAll,
        };
        let filtered = filter_tests_for_target(&raw_src, mode, target_env_for(self.ws.target));
        let root_mod_name = format!("__bin_test_{}", bin.name);

        let mut modules = vec![ModuleInput {
            name: root_mod_name.clone(),
            package_name: Some(pkg.name.clone()),
            files: vec![(bin.path.display().to_string(), filtered.source)],
        }];

        let mut dep_mods = Vec::new();
        if pkg.targets.lib.is_some() {
            dep_mods.extend(load_library_modules(pkg, &pkg.name)?);
            // Same package as the binary. The library already ran as its own suite.
            filter_tests_in_modules(
                &mut dep_mods,
                TestStripMode::StripAll,
                target_env_for(self.ws.target),
            );
        }

        let mut collector = DepCollector::new(&mut self.rust_cache);
        collector.collect_package_rust_deps(pkg, self.ws.target)?;
        collector.collect_transitive_deps(self.ws, pkg, true)?;
        dep_mods.extend(collector.dep_modules);
        let rust_bindings = collector.rust_bindings;
        let external_modules = collector.external_modules;
        modules.extend(dep_mods);

        let input = PackageInput {
            package_name: pkg.name.clone(),
            root_module_name: root_mod_name,
            modules,
            external_modules,
        };

        let label = format!("unittests bin `{}` ({})", bin.name, pkg.name);
        let test_bin_name = format!("{}_unittests_bin_{}", pkg.name, bin.name);
        self.execute_test_package(
            &pkg.name,
            &label,
            &test_bin_name,
            &input,
            &rust_bindings,
            filtered.kept_tests,
        )
    }

    fn run_integration_suite(
        &mut self,
        pkg: &PackageInfo,
        suite: &crate::workspace::IntegrationTestTarget,
        filter: Option<&str>,
    ) -> Result<(), BuildError> {
        let raw_src = fs::read_to_string(&suite.path).map_err(|source| BuildError::Io {
            action: "read integration test file",
            path: suite.path.clone(),
            source,
        })?;
        let mode = match filter {
            Some(pat) => TestStripMode::Filter(pat),
            None => TestStripMode::KeepAll,
        };
        let filtered = filter_tests_for_target(&raw_src, mode, target_env_for(self.ws.target));

        // Compile integration tests as an external package so `finch-sema` enforces
        // cross-package `pub` visibility and trait coherence boundaries!
        let test_pkg_name = format!("__test_{}_{}", pkg.name, suite.name);
        let test_mod_name = format!("__test_{}", suite.name);

        let mut modules = vec![ModuleInput {
            name: test_mod_name.clone(),
            package_name: Some(test_pkg_name.clone()),
            files: vec![(suite.path.display().to_string(), filtered.source)],
        }];

        let mut dep_mods = Vec::new();
        if pkg.targets.lib.is_some() {
            dep_mods.extend(load_library_modules(pkg, &pkg.name)?);
        }

        let mut collector = DepCollector::new(&mut self.rust_cache);
        collector.collect_package_rust_deps(pkg, self.ws.target)?;
        collector.collect_transitive_deps(self.ws, pkg, true)?;
        dep_mods.extend(collector.dep_modules);
        let rust_bindings = collector.rust_bindings;
        let external_modules = collector.external_modules;
        modules.extend(dep_mods);

        let input = PackageInput {
            package_name: test_pkg_name,
            root_module_name: test_mod_name,
            modules,
            external_modules,
        };

        let label = format!("tests/{}.finch ({})", suite.name, pkg.name);
        let test_bin_name = format!("{}_itest_{}", pkg.name, suite.name);
        self.execute_test_package(
            &pkg.name,
            &label,
            &test_bin_name,
            &input,
            &rust_bindings,
            filtered.kept_tests,
        )
    }

    fn execute_test_package(
        &mut self,
        pkg_name: &str,
        label: &str,
        test_bin_name: &str,
        pkg_input: &PackageInput,
        rust_bindings: &[ResolvedRustBinding],
        matched_tests: Vec<String>,
    ) -> Result<(), BuildError> {
        let mut sema = run_sema_reporting(pkg_input, self.ws.target, ImportGraph::Tests)?;
        if let Some(filter) = self.options.name_filter.as_deref() {
            sema.package.filter_tests(filter);
        }
        let matched_tests = if matched_tests.is_empty() {
            matched_tests
        } else {
            sema.package
                .test_cases()
                .into_iter()
                .map(|(_, name, _)| name)
                .collect()
        };

        println!("     Running {label}");
        if matched_tests.is_empty() {
            println!("running 0 tests");
            println!("test result: ok. 0 passed; 0 failed\n");
            self.summary.suites.push(SuiteResult {
                package_name: pkg_name.to_string(),
                label: label.to_string(),
                matched_tests,
                passed: 0,
                failed: 0,
                stdout: String::new(),
                stderr: String::new(),
            });
            return Ok(());
        }

        let compiled_obj = Product::Tests
            .lower(sema, self.ws.target, self.config.release)?
            .emit()?;

        let deps_dir = self
            .ws
            .target_dir
            .join(self.config.profile_dir_name())
            .join("deps");
        fs::create_dir_all(&deps_dir).map_err(|source| BuildError::Io {
            action: "create deps directory for test binary",
            path: deps_dir.clone(),
            source,
        })?;
        let test_bin_path = deps_dir.join(test_bin_name);

        let link_opts =
            self.native
                .link_options(self.ws, self.config, &test_bin_path, rust_bindings)?;
        let linked = link_executable(&compiled_obj, &link_opts)?;

        println!(
            "running {} test{}",
            matched_tests.len(),
            if matched_tests.len() == 1 { "" } else { "s" }
        );

        let mut passed = 0;
        let mut failed = 0;
        let mut stdout = String::new();
        let mut stderr = String::new();
        finchc::testing::run_cases(
            &linked.output_path,
            matched_tests.len(),
            self.options.workers,
            finchc::testing::TestOutput::Capture,
            |batch| {
                let output = batch.output;
                let out = String::from_utf8_lossy(&output.stdout);
                let err = String::from_utf8_lossy(&output.stderr);
                stdout.push_str(&out);
                stderr.push_str(&err);
                let end = batch.cases.end;
                for index in batch.cases {
                    let name = &matched_tests[index];
                    if index + 1 == end && !output.status.success() {
                        failed += 1;
                        println!("test {name} ... FAILED");
                        eprintln!("{out}{err}test {name} exited with {}", output.status);
                    } else {
                        passed += 1;
                        println!("test {name} ... ok");
                    }
                }
            },
        )
        .map_err(|source| BuildError::Io {
            action: "execute test binary",
            path: linked.output_path.clone(),
            source,
        })?;
        let result = if failed == 0 { "ok" } else { "FAILED" };
        println!("test result: {result}. {passed} passed; {failed} failed\n");
        self.summary.total_passed += passed;
        self.summary.total_failed += failed;
        self.summary.suites.push(SuiteResult {
            package_name: pkg_name.to_string(),
            label: label.to_string(),
            matched_tests,
            passed,
            failed,
            stdout,
            stderr,
        });

        Ok(())
    }
}
