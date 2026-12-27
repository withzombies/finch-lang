//! `finchc build`, `run` and `test`: check, lower, emit, link and execute.

use std::path::{Path, PathBuf};
use std::process::Command;

use finch_abi::SupportedTarget;
use finch_codegen::{LinkOptions, LinkedExecutable, link_objects};
use finch_diagnostics::{ColorMode, DiagnosticEmitter};
use finch_sema::SemaOutput;

use super::{DriverError, check_loaded_project};
use crate::backend::Product;
use crate::cli::{BuildArgs, CompileOptions, RunArgs, TestArgs};
use crate::live::ScopedDir;
use crate::native_libraries::NativeLibraries;
use crate::project::{load_project_for, parent_or_dot};
use crate::runtime_locator::RuntimeLocateError;
use crate::testing::TestCase;

/// Result of running `finchc build`.
#[derive(Debug)]
pub struct BuildOutcome {
    /// The hash seed in the executable, unless it draws one at each start.
    pub hash_seed: Option<u64>,
    /// Selected test names in harness order, empty for normal builds.
    pub test_cases: Vec<TestCase>,
    pub target: SupportedTarget,
    pub linked: LinkedExecutable,
}

/// A successful type check can still carry actionable source diagnostics.
pub fn report_warnings(output: &SemaOutput, color: ColorMode) {
    eprint!("{}", render_warnings(output, color));
}

/// The text of the warnings in full lines, or nothing if there are none.
pub fn render_warnings(output: &SemaOutput, color: ColorMode) -> String {
    if output.diagnostics.warning_count() == 0 {
        return String::new();
    }
    DiagnosticEmitter::new(&output.source_map, color).render_bag(&output.diagnostics)
}

/// Runs the full compilation pipeline and links a standalone executable (`finchc build`).
/// Warnings go to stderr in `color`.
pub fn build(
    args: &BuildArgs,
    test_mode: bool,
    color: ColorMode,
) -> Result<BuildOutcome, DriverError> {
    let output = Output {
        path: args.output.as_deref(),
        keep_obj: args.keep_obj,
    };
    build_filtered(&args.compile, output, test_mode, &[], color)
}

/// Where the executable goes, and whether its object file stays beside it.
struct Output<'a> {
    path: Option<&'a Path>,
    keep_obj: bool,
}

fn build_filtered(
    args: &CompileOptions,
    output: Output<'_>,
    test_mode: bool,
    filters: &[String],
    color: ColorMode,
) -> Result<BuildOutcome, DriverError> {
    let product = if test_mode {
        Product::Tests
    } else {
        Product::Binary
    };
    let graph = product.graph();
    let project = load_project_for(args.path.as_deref(), args.target.as_deref(), graph)?;
    let mut checked = check_loaded_project(&project, graph)?;
    report_warnings(&checked.sema, color);
    checked.sema.package.filter_tests(filters);
    let test_cases = TestCase::of_program(checked.sema.package.test_cases());

    // If the user explicitly passed `--runtime-lib <path>`, validate it immediately
    // after semantic checking so missing explicit runtime libraries surface a clean
    // diagnostic without panicking or doing wasted backend work (historical design archive: `book/plan.md`).
    if let Some(explicit_rt) = &args.runtime_lib
        && !explicit_rt.is_file()
    {
        return Err(DriverError::Runtime(RuntimeLocateError::ExplicitMissing {
            path: explicit_rt.clone(),
        }));
    }

    let compiled_obj = product
        .lower(checked.sema, project.target, args.release)?
        .emit()?;

    // Only now locate `libfinch_rt.a` and compile the `[rust.*]` companion
    // wrapper crates in `.finch-cache/`: a lowering error comes first.
    let output_path = output
        .path
        .map_or_else(|| project.default_output_path(), Path::to_path_buf);
    let mut link_opts = NativeLibraries::default().link_options(
        project.target,
        args.release,
        args.runtime_lib.as_deref(),
        &project.effective_cache_dir(),
        &output_path,
        &project.rust_deps,
    )?;
    if output.keep_obj {
        let obj_path = keep_object_path(&output_path);
        link_opts = link_opts.with_keep_object(obj_path);
    }

    let linked = link(&[&compiled_obj.object_bytes], &link_opts)?;

    Ok(BuildOutcome {
        hash_seed: compiled_obj.hash_seed,
        test_cases,
        target: project.target,
        linked,
    })
}

/// Builds a Finch file or package to a temporary executable and executes it,
/// streaming stdout/stderr directly to the parent terminal (`finchc run`).
pub fn run_interactive(args: &RunArgs, color: ColorMode) -> Result<i32, DriverError> {
    let tmp = ScopedDir::create()?;
    let app = tmp.path().join("finch_app");
    let output = Output {
        path: Some(&app),
        keep_obj: false,
    };
    let binary = build_filtered(&args.compile, output, false, &[], color)?
        .linked
        .output_path;
    let status = Command::new(&binary)
        .args(&args.app_args)
        .status()
        .map_err(DriverError::io("execute compiled binary", &binary))?;
    Ok(status.code().unwrap_or(1))
}

/// Builds and runs `@Test` suites (`finchc test`).
pub fn test_interactive(args: &TestArgs, color: ColorMode) -> Result<i32, DriverError> {
    use crate::testing::{Tally, run_cases};

    let folder = ScopedDir::create()?;
    let tests = folder.path().join("tests");
    let output = Output {
        path: Some(&tests),
        keep_obj: false,
    };
    let outcome = build_filtered(&args.compile, output, true, &args.filters, color)?;
    let program = &outcome.linked.output_path;
    let mut tally = Tally::default();
    run_cases(program, &folder, &outcome.test_cases, &args.run, |case| {
        tally.report(None, case)
    })
    .map_err(DriverError::io("execute test binary", program))?;
    let repeated = tally.repeated();
    if !repeated.is_empty() {
        println!("\n{repeated}");
    }
    println!("tests passed:\n{}", tally.passed);
    for (what, count) in [("failed", tally.failed()), ("skipped", tally.skipped)] {
        if count > 0 {
            println!("tests {what}:\n{count}");
        }
    }
    if tally.failed() > 0
        && let Some(note) = crate::hash_seed::how_to_repeat(outcome.hash_seed)
    {
        eprintln!("{note}");
    }
    Ok(i32::from(!tally.is_ok(args.run.deny_skips)))
}

/// Link `objects` in a folder beside the output, so that a build which fails or
/// is stopped leaves the output as it was and no other file.
pub fn link(objects: &[&[u8]], options: &LinkOptions) -> Result<LinkedExecutable, DriverError> {
    let work = ScopedDir::create_in(parent_or_dot(&options.output_path), ".finch-link-")?;
    Ok(link_objects(objects, options, work.path())?)
}

fn keep_object_path(output_path: &Path) -> PathBuf {
    let mut os = output_path.as_os_str().to_os_string();
    os.push(".o");
    PathBuf::from(os)
}
