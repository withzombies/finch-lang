//! Scoped per-package Finch test runner (`finch test`) supporting:
//! - Unit `@Test` functions in `src/**/*.finch`
//! - External integration tests in `tests/*.finch` (compiled as a separate package
//!   to enforce `pub` API boundaries, with `[dev-dependencies]` linked!)
//! - Token-accurate `@Test` blanking via `finch_syntax::lexer::lex` so upstream
//!   dependencies' `@Test` functions NEVER leak into downstream test runs and
//!   substring `[filter]` preserves exact byte offsets in `SourceMap`.

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::process::Command;

use finch_bindgen::build_generated_wrapper_staticlib;
use finch_codegen::{CodegenOptions, EntryMode, LinkOptions, compile_module, link_executable};
use finch_diagnostics::{DiagnosticBag, FileId};
use finch_mir::{LowerOptions, lower_typed_package};
use finch_sema::{ModuleInput, PackageInput};
use finch_syntax::lexer::lex;
use finch_syntax::lexer::token::{Keyword, TokenKind};
use finchc::{RuntimeSearchConfig, locate_runtime_lib};

use crate::linker::{BuildConfig, BuildError, DepCollector, ResolvedRustBinding, run_sema_checked};
use crate::workspace::{
    PackageInfo, Workspace, WorkspaceError, load_library_modules, load_pure_main_modules,
};

/// Options controlling `finch test` execution.
#[derive(Debug, Clone, Default)]
pub struct TestRunOptions {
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
    /// Blank every `@Test` attribute (used for upstream dependencies).
    StripAll,
    /// Keep all `@Test` attributes.
    KeepAll,
    /// Keep only `@Test` functions whose name contains `substring`.
    Filter(&'a str),
}

/// Result of scanning and optionally blanking `@Test` tokens in one `.finch` file.
#[derive(Debug, Clone)]
pub struct FilteredSource {
    /// Source text with non-selected `@Test` tokens replaced by 5 ASCII spaces (`"     "`),
    /// preserving exact byte offsets and line/column numbers.
    pub source: String,
    /// Names of `@Test` functions that remain active.
    pub kept_tests: Vec<String>,
}

/// Scans `source` with `finch_syntax::lexer::lex` and blanks non-selected `@Test`
/// attribute tokens to ASCII spaces while preserving exact byte offsets.
pub fn filter_test_attributes(source: &str, mode: TestStripMode<'_>) -> FilteredSource {
    let mut bag = DiagnosticBag::new();
    let tokens = lex(FileId::new(0), source, &mut bag);
    let mut bytes = source.as_bytes().to_vec();
    let mut kept_tests = Vec::new();

    for idx in 0..tokens.len() {
        let Some(tok) = tokens.get(idx) else {
            continue;
        };
        if tok.kind != TokenKind::At {
            continue;
        }
        let Some(next) = tokens.get(idx + 1) else {
            continue;
        };
        if !matches!(&next.kind, TokenKind::Ident(ident) if ident == "Test") {
            continue;
        }

        // Look ahead past newlines/doc comments/`pub` to find `func <name>`.
        let mut cursor = idx + 2;
        while let Some(ahead) = tokens.get(cursor) {
            match &ahead.kind {
                TokenKind::VirtualSemi
                | TokenKind::Semi
                | TokenKind::DocComment(_)
                | TokenKind::Kw(Keyword::Pub) => {
                    cursor += 1;
                }
                _ => break,
            }
        }

        let fn_name = if let (Some(fn_kw), Some(fn_ident)) =
            (tokens.get(cursor), tokens.get(cursor + 1))
            && fn_kw.kind == TokenKind::Kw(Keyword::Func)
            && let TokenKind::Ident(name) = &fn_ident.kind
        {
            Some(name.as_str())
        } else {
            None
        };

        let keep = match (mode, fn_name) {
            (TestStripMode::StripAll, _) => false,
            (TestStripMode::KeepAll, Some(_)) => true,
            (TestStripMode::KeepAll, None) => true,
            (TestStripMode::Filter(pat), Some(name)) => name.contains(pat),
            (TestStripMode::Filter(_), None) => false,
        };

        if keep {
            if let Some(name) = fn_name {
                kept_tests.push(name.to_string());
            }
        } else {
            let start = tok.span.start.to_usize();
            let end = next.span.end.to_usize();
            if start <= end
                && let Some(slice) = bytes.get_mut(start..end)
            {
                for b in slice {
                    if *b != b'\n' && *b != b'\r' {
                        *b = b' ';
                    }
                }
            }
        }
    }

    let rewritten = String::from_utf8(bytes).unwrap_or_else(|_| source.to_string());
    FilteredSource {
        source: rewritten,
        kept_tests,
    }
}

/// Strips `@Test` attributes from every file in `modules` in place.
pub fn strip_all_tests_in_modules(modules: &mut [ModuleInput]) {
    for module in modules {
        for (_name, source) in &mut module.files {
            let filtered = filter_test_attributes(source, TestStripMode::StripAll);
            *source = filtered.source;
        }
    }
}

/// Filters `@Test` attributes across `modules` and returns all kept test names.
pub fn filter_tests_in_modules(modules: &mut [ModuleInput], pattern: Option<&str>) -> Vec<String> {
    let mode = match pattern {
        Some(pat) => TestStripMode::Filter(pat),
        None => TestStripMode::KeepAll,
    };
    let mut kept = Vec::new();
    for module in modules {
        for (_name, source) in &mut module.files {
            let filtered = filter_test_attributes(source, mode);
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
        ws,
        config,
        rust_cache: BTreeMap::new(),
        rust_archives: BTreeMap::new(),
        runtime_lib: None,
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
    ws: &'a Workspace,
    config: &'a BuildConfig,
    rust_cache: BTreeMap<String, ResolvedRustBinding>,
    rust_archives: BTreeMap<String, PathBuf>,
    runtime_lib: Option<PathBuf>,
    summary: TestSummary,
}

impl<'a> TestRunnerSession<'a> {
    fn ensure_runtime_lib(&mut self) -> Result<PathBuf, BuildError> {
        if let Some(existing) = &self.runtime_lib {
            return Ok(existing.clone());
        }
        let rt = locate_runtime_lib(&RuntimeSearchConfig {
            explicit_path: self.config.runtime_lib.clone(),
            env_override: None,
            exe_path_override: None,
            workspace_search_start: None,
            release: self.config.release,
            allow_cargo_build: true,
        })?;
        self.runtime_lib = Some(rt.clone());
        Ok(rt)
    }

    fn ensure_rust_archives(
        &mut self,
        bindings: &[ResolvedRustBinding],
    ) -> Result<Vec<PathBuf>, BuildError> {
        let mut archives = Vec::with_capacity(bindings.len());
        for b in bindings {
            if let Some(cached) = self.rust_archives.get(&b.package_name) {
                archives.push(cached.clone());
                continue;
            }
            let archive = build_generated_wrapper_staticlib(
                &b.binding,
                &b.manifest_dir,
                &b.config,
                self.ws.target,
                &self.ws.cache_dir,
                self.config.release,
            )?;
            self.rust_archives
                .insert(b.package_name.clone(), archive.clone());
            archives.push(archive);
        }
        Ok(archives)
    }

    fn run_lib_unit_tests(
        &mut self,
        pkg: &PackageInfo,
        filter: Option<&str>,
    ) -> Result<(), BuildError> {
        let mut own_mods = load_library_modules(pkg, &pkg.name)?;
        let kept_tests = filter_tests_in_modules(&mut own_mods, filter);

        let mut collector = DepCollector::new(&mut self.rust_cache);
        collector.collect_package_rust_deps(pkg, self.ws.target)?;
        collector.collect_transitive_deps(self.ws, pkg, true)?;
        strip_all_tests_in_modules(&mut collector.dep_modules);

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
        let kept_tests = filter_tests_in_modules(&mut own_mods, filter);

        let mut collector = DepCollector::new(&mut self.rust_cache);
        collector.collect_package_rust_deps(pkg, self.ws.target)?;
        collector.collect_transitive_deps(self.ws, pkg, true)?;
        strip_all_tests_in_modules(&mut collector.dep_modules);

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
        let all_bin_tests = filter_test_attributes(&raw_src, TestStripMode::KeepAll);
        if all_bin_tests.kept_tests.is_empty() {
            return Ok(());
        }

        let mode = match filter {
            Some(pat) => TestStripMode::Filter(pat),
            None => TestStripMode::KeepAll,
        };
        let filtered = filter_test_attributes(&raw_src, mode);
        let root_mod_name = format!("__bin_test_{}", bin.name);

        let mut modules = vec![ModuleInput {
            name: root_mod_name.clone(),
            package_name: Some(pkg.name.clone()),
            files: vec![(bin.path.display().to_string(), filtered.source)],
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
        strip_all_tests_in_modules(&mut dep_mods);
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
        let filtered = filter_test_attributes(&raw_src, mode);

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
        strip_all_tests_in_modules(&mut dep_mods);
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
        let sema = run_sema_checked(pkg_input, self.ws.target)?;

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

        let lower_opts = LowerOptions {
            debug_assertions: !self.config.release,
            optimize: self.config.release,
            test_mode: true,
        };
        let mir_module = lower_typed_package(&sema.package, &lower_opts).map_err(|bag| {
            BuildError::MirLowering {
                source_map: sema.source_map,
                diagnostics: bag,
            }
        })?;

        let cg_opts = CodegenOptions::for_target(self.ws.target)
            .with_opt_level(self.config.opt_level())
            .with_entry_mode(EntryMode::RuntimeMain);
        let compiled_obj = compile_module(&mir_module, &cg_opts)?;

        let runtime_lib = self.ensure_runtime_lib()?;
        let rust_archives = self.ensure_rust_archives(rust_bindings)?;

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

        let mut link_opts =
            LinkOptions::new(self.ws.target, &test_bin_path).with_runtime_lib(&runtime_lib);
        for archive in &rust_archives {
            link_opts = link_opts.with_extra_lib(archive);
        }
        let linked = link_executable(&compiled_obj, &link_opts)?;

        println!(
            "running {} test{}",
            matched_tests.len(),
            if matched_tests.len() == 1 { "" } else { "s" }
        );

        let output = Command::new(&linked.output_path)
            .output()
            .map_err(|source| BuildError::Io {
                action: "execute compiled test binary",
                path: linked.output_path.clone(),
                source,
            })?;

        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();

        let (passed, failed) = if output.status.success() {
            for name in &matched_tests {
                println!("test {name} ... ok");
            }
            println!(
                "test result: ok. {} passed; 0 failed\n",
                matched_tests.len()
            );
            (matched_tests.len(), 0)
        } else {
            let started = count_started_tests(&stdout);
            let completed = started.saturating_sub(1);
            let failed_idx = started.saturating_sub(1);
            for (i, name) in matched_tests.iter().enumerate() {
                if i < completed {
                    println!("test {name} ... ok");
                } else if i == failed_idx {
                    println!("test {name} ... FAILED");
                }
            }
            if !stdout.trim().is_empty() {
                eprintln!("{stdout}");
            }
            if !stderr.trim().is_empty() {
                eprintln!("{stderr}");
            }
            let failed_cnt = matched_tests.len().saturating_sub(completed).max(1);
            println!("test result: FAILED. {completed} passed; {failed_cnt} failed\n");
            (completed, failed_cnt)
        };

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

fn count_started_tests(stdout: &str) -> usize {
    stdout
        .lines()
        .filter(|line| line.starts_with("test ") && line.ends_with(" ..."))
        .count()
}
