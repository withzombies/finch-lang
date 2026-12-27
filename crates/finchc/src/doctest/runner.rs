//! Markdown file discovery, bounded parallel doctest compilation, and deterministic
//! serial native execution.

use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

use finch_abi::SupportedTarget;
use finch_bindgen::validate_target;
use finch_codegen::{LinkOptions, compile_verified};
use finch_diagnostics::{ColorMode, DiagnosticEmitter};
use finch_lint::LintConfig;
use finch_sema::{PackageInput, SemaConfig, check_package};

use super::extract::chapter_doctests;
use super::lint;
use super::prepare::prepare;
use super::{DoctestBlock, DoctestFailure, DoctestMode, DoctestOptions, DoctestReport};
use crate::backend::{LoweredProgram, Product};
use crate::driver::{DriverError, link};
use crate::fsutil::unique_name;
use crate::live::{self, ScopedDir};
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

    let programs = if opts.run {
        let runtime = locate_runtime_lib(&RuntimeSearchConfig {
            target: Some(target),
            explicit_path: opts.runtime_lib.clone(),
            release: opts.release,
            allow_cargo_build: true,
            ..Default::default()
        })?;
        Some(Programs {
            runtime,
            folder: ScopedDir::create()?,
        })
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
    report.check(blocks, target, opts, programs.as_ref(), color)?;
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
        programs: Option<&Programs>,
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
                    programs,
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
                Ok(Some(program)) => program.run().err(),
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

fn check_single_doctest<'a>(
    block: &DoctestBlock,
    config: &LintConfig,
    release: bool,
    programs: Option<&'a Programs>,
    color: ColorMode,
    warnings: &mut Vec<String>,
) -> Result<Option<DoctestProgram<'a>>, String> {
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
        && let Some(programs) = programs
    {
        return programs.compile(program.into_test()).map(Some);
    }
    Ok(None)
}

/// What it takes to link and run examples.
pub(super) struct Programs {
    runtime: PathBuf,
    /// For the programs and their output. Nothing in it outlives this run.
    folder: ScopedDir,
}

struct DoctestProgram<'a> {
    path: PathBuf,
    hash_seed: Option<u64>,
    folder: &'a ScopedDir,
}

impl Programs {
    fn compile(&self, program: LoweredProgram) -> Result<DoctestProgram<'_>, String> {
        let compiled = compile_verified(&program.mir, &program.options)
            .map_err(|err| format!("codegen failed for doctest: {err}"))?;
        let path = self.folder.path().join(unique_name("doctest"));
        let options =
            LinkOptions::new(program.options.target, &path).with_runtime_lib(&self.runtime);
        link(&[&compiled.object_bytes], &options)
            .map_err(|err| format!("linking failed for doctest: {err}"))?;
        Ok(DoctestProgram {
            path,
            hash_seed: compiled.hash_seed,
            folder: &self.folder,
        })
    }
}

impl DoctestProgram<'_> {
    fn run(&self) -> Result<(), String> {
        // A process that the example leaves behind can hold a pipe open.
        let streams = ["stdout", "stderr"].map(|name| self.path.with_extension(name));
        let [stdout, stderr] = &streams;
        let run = || {
            let mut command = Command::new(&self.path);
            command
                .stdin(Stdio::null())
                .stdout(File::create(stdout)?)
                .stderr(File::create(stderr)?);
            live::run(self.folder.path(), Vec::new(), &mut command, None, None)
        };
        let failed = |err| format!("failed to execute doctest binary: {err}");
        let status = run().map_err(failed)?.status;
        if status.success() {
            return Ok(());
        }
        let [stdout, stderr] = streams.map(|file| fs::read(file).unwrap_or_default());
        Err(format!(
            "doctest exited with non-zero status ({status})\nstdout:\n{}\nstderr:\n{}\n{}",
            String::from_utf8_lossy(&stdout),
            String::from_utf8_lossy(&stderr),
            crate::hash_seed::how_to_repeat(self.hash_seed).unwrap_or_default(),
        ))
    }
}

impl Drop for DoctestProgram<'_> {
    /// The programs of a whole book are large, so each goes when it is done.
    fn drop(&mut self) {
        for file in ["", "stdout", "stderr"] {
            let _ = fs::remove_file(self.path.with_extension(file));
        }
    }
}
