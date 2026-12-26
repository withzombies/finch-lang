//! Markdown file discovery, bounded parallel doctest compilation, and deterministic
//! serial native execution.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command as ProcessCommand;
use std::sync::atomic::{AtomicUsize, Ordering};

use finch_abi::SupportedTarget;
use finch_bindgen::validate_target;
use finch_codegen::{LinkOptions, compile_verified, link_executable};
use finch_diagnostics::{ColorMode, DiagnosticEmitter};
use finch_lint::LintConfig;
use finch_sema::{PackageInput, SemaConfig, check_package};

use super::extract::chapter_doctests;
use super::lint;
use super::prepare::prepare;
use super::{DoctestBlock, DoctestFailure, DoctestMode, DoctestOptions, DoctestReport};
use crate::backend::{LoweredProgram, Product};
use crate::driver::{DriverError, unique_name};
use crate::runtime_locator::{RuntimeSearchConfig, locate_runtime_lib};
use crate::stdlib_docs::Reference;

/// Discovers Markdown (`.md`) files under `target_path` in deterministic sorted order.
pub fn discover_markdown_files(target_path: Option<&Path>) -> Result<Vec<PathBuf>, DriverError> {
    let root = match target_path {
        Some(p) => p.to_path_buf(),
        None => default_doctest_root()?,
    };

    if !root.exists() {
        return Err(DriverError::Io {
            action: "locate doctest path",
            path: root,
            source: std::io::Error::new(std::io::ErrorKind::NotFound, "path does not exist"),
        });
    }

    let mut files = Vec::new();
    if root.is_file() {
        files.push(root);
    } else {
        collect_markdown_recursive(&root, &mut files)?;
        files.sort();
    }
    Ok(files)
}

fn default_doctest_root() -> Result<PathBuf, DriverError> {
    for candidate in ["guide/src", "doc", "README.md"] {
        let p = PathBuf::from(candidate);
        if p.exists() {
            return Ok(p);
        }
    }
    Err(DriverError::Io {
        action: "discover default doctest path (tried `guide/src`, `doc`, `README.md`)",
        path: PathBuf::from("guide/src"),
        source: std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "no default Markdown documentation directory found",
        ),
    })
}

fn collect_markdown_recursive(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), DriverError> {
    let entries = fs::read_dir(dir).map_err(DriverError::io("read directory", dir))?;

    let mut paths = Vec::new();
    for entry_res in entries {
        let entry = entry_res.map_err(DriverError::io("read directory entry", dir))?;
        paths.push(entry.path());
    }
    paths.sort();

    for path in paths {
        if path.is_dir() {
            // Skip build output & git metadata directories.
            if let Some(name) = path.file_name().and_then(|n| n.to_str())
                && matches!(name, "target" | ".git" | ".finch-cache" | "node_modules")
            {
                continue;
            }
            collect_markdown_recursive(&path, out)?;
        } else if path.extension().and_then(|e| e.to_str()) == Some("md") {
            out.push(path);
        }
    }
    Ok(())
}

/// Runs Finch Markdown doctests according to `opts` and returns a structured [`DoctestReport`].
pub fn run_doctests(opts: &DoctestOptions, color: ColorMode) -> Result<DoctestReport, DriverError> {
    let target = validate_target(opts.target.as_deref())?;
    let files = discover_markdown_files(opts.path.as_deref())?;

    let runtime_lib = if opts.run {
        Some(locate_runtime_lib(&RuntimeSearchConfig {
            target: Some(target),
            explicit_path: opts.runtime_lib.clone(),
            release: opts.release,
            allow_cargo_build: true,
            ..Default::default()
        })?)
    } else {
        None
    };

    let mut report = DoctestReport {
        files_scanned: files.len(),
        ..DoctestReport::default()
    };

    let mut reference = Reference::default();
    let mut blocks = Vec::new();
    for file in &files {
        let mut markdown =
            fs::read_to_string(file).map_err(DriverError::io("read markdown file", file))?;

        for block in chapter_doctests(&mut reference, file, &mut markdown, target)? {
            if opts.filter.as_ref().is_some_and(|filter| {
                !file.to_string_lossy().contains(filter) && !block.display_label().contains(filter)
            }) {
                report.ignored += 1;
            } else {
                blocks.push(block);
            }
        }
    }
    report.check(blocks, target, opts, runtime_lib.as_deref(), color)?;
    Ok(report)
}

impl DoctestReport {
    /// The editor reloads the entire book on a single edit. Check independent
    /// snippets concurrently with a bounded number of compiler instances. Keep
    /// native execution serial because examples may use files or a shared port.
    pub(super) fn check(
        &mut self,
        mut blocks: Vec<DoctestBlock>,
        target: SupportedTarget,
        opts: &DoctestOptions,
        runtime: Option<&Path>,
        color: ColorMode,
    ) -> Result<(), DriverError> {
        let total = blocks.len();
        blocks.retain(|block| block.mode != DoctestMode::Ignore);
        self.ignored += total - blocks.len();
        let workers = std::thread::available_parallelism()
            .map_or(1, |n| n.get())
            .min(6)
            .min(blocks.len());
        let next = AtomicUsize::new(0);
        let config = LintConfig {
            target,
            extended: opts.extended,
            deny_warnings: opts.deny_warnings,
            ..LintConfig::default()
        };
        let check = || {
            let mut findings = Vec::new();
            loop {
                let i = next.fetch_add(1, Ordering::Relaxed);
                let Some(block) = blocks.get(i) else { break };
                let mut warnings = Vec::new();
                let outcome = check_single_doctest(
                    block,
                    &config,
                    opts.release,
                    runtime,
                    color,
                    &mut warnings,
                );
                if !matches!(outcome, Ok(None)) || !warnings.is_empty() {
                    findings.push((i, warnings, outcome));
                }
            }
            findings
        };
        let mut findings = std::thread::scope(|scope| {
            let mut handles = Vec::new();
            for _ in 1..workers {
                // A build on a resource-constrained host can keep going with
                // fewer workers. The calling thread also drains the same queue.
                let worker = std::thread::Builder::new().stack_size(16 * 1024 * 1024);
                if let Ok(handle) = worker.spawn_scoped(scope, check) {
                    handles.push(handle);
                }
            }
            let mut findings = check();
            for handle in handles {
                findings.extend(handle.join().map_err(|_| DriverError::Io {
                    action: "check Finch examples in",
                    path: PathBuf::from("<book>"),
                    source: std::io::Error::other("a doctest worker terminated unexpectedly"),
                })?);
            }
            Ok::<_, DriverError>(findings)
        })?;
        // Publish diagnostics and execute compiled binaries serially in chapter
        // and source order, regardless of which blocks finished compiling first.
        findings.sort_unstable_by_key(|(i, ..)| *i);
        self.passed += blocks.len();
        for (i, warnings, outcome) in findings {
            self.warnings.extend(warnings);
            let error = match outcome {
                Err(reason) => Some(reason),
                Ok(Some(binary)) => execute_doctest_binary(&binary).err(),
                Ok(None) => None,
            };
            if let Some(reason) = error
                && let Some(block) = blocks.get(i)
            {
                self.passed -= 1;
                self.failed += 1;
                self.failures.push(DoctestFailure {
                    file: block.file.clone(),
                    start_line: block.start_line,
                    index: block.index,
                    mode: block.mode,
                    reason,
                });
            }
        }
        Ok(())
    }
}

struct TempDoctestBinary {
    path: PathBuf,
    hash_seed: Option<u64>,
}

impl Drop for TempDoctestBinary {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

fn check_single_doctest(
    block: &DoctestBlock,
    config: &LintConfig,
    release: bool,
    runtime_lib: Option<&Path>,
    color: ColorMode,
    warnings: &mut Vec<String>,
) -> Result<Option<TempDoctestBinary>, String> {
    let target = config.target;
    let mut projection = lint::Projection::default();
    let prepared = prepare(&block.raw_source, &mut projection);
    let virtual_name = block.display_label();
    let pkg_input = PackageInput::single_file(virtual_name, prepared.source);
    let sema = check_package(&pkg_input, SemaConfig { target });
    let expect_failure = block.mode == DoctestMode::CompileFail;
    if !sema.is_ok() {
        if expect_failure {
            return Ok(None);
        }
        return Err(DiagnosticEmitter::new(&sema.source_map, color).render_bag(&sema.diagnostics));
    }

    if !expect_failure {
        *warnings = projection.warnings(block, &sema, config, color);
    }
    let product = if prepared.has_main {
        Product::Binary
    } else if prepared.has_test {
        Product::Tests
    } else {
        Product::Library
    };
    let program = match product.lower(sema, target, release) {
        Err(_) if expect_failure => return Ok(None),
        Err(error) => {
            return Err(
                DiagnosticEmitter::new(&error.source_map, color).render_bag(&error.diagnostics)
            );
        }
        Ok(_) if expect_failure => {
            return Err(
                "expected doctest marked `compile_fail` to fail compilation, but it succeeded with 0 errors"
                    .to_string(),
            );
        }
        Ok(program) => program,
    };

    if config.deny_warnings && !warnings.is_empty() {
        return Err("lint warnings denied by --deny-warnings".to_string());
    }
    if block.mode == DoctestMode::Check
        && (prepared.has_main || prepared.has_test)
        && let Some(rt_lib) = runtime_lib
    {
        return compile_doctest_binary(program.into_test(), rt_lib).map(Some);
    }
    Ok(None)
}

fn compile_doctest_binary(
    program: LoweredProgram,
    runtime_lib: &Path,
) -> Result<TempDoctestBinary, String> {
    let target = program.options.target;
    let compiled = compile_verified(&program.mir, &program.options)
        .map_err(|err| format!("codegen failed for doctest: {err}"))?;

    let bin_path = std::env::temp_dir().join(unique_name("finch_doctest"));

    let link_opts = LinkOptions::new(target, bin_path).with_runtime_lib(runtime_lib.to_path_buf());
    let linked = link_executable(&compiled, &link_opts)
        .map_err(|err| format!("linking failed for doctest: {err}"))?;

    Ok(TempDoctestBinary {
        path: linked.output_path,
        hash_seed: compiled.hash_seed,
    })
}

fn execute_doctest_binary(binary: &TempDoctestBinary) -> Result<(), String> {
    let output = ProcessCommand::new(&binary.path)
        .output()
        .map_err(|err| format!("failed to execute doctest binary: {err}"))?;
    if !output.status.success() {
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        let note = crate::hash_seed::how_to_repeat(binary.hash_seed).unwrap_or_default();
        return Err(format!(
            "doctest exited with non-zero status ({})\nstdout:\n{stdout}\nstderr:\n{stderr}\n{note}",
            output.status
        ));
    }

    Ok(())
}
