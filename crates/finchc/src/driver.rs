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

use core::fmt::{self, Write as _};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;

use finch_abi::SupportedTarget;
use finch_bindgen::{BindgenError, build_generated_wrapper_staticlib};
use finch_codegen::{
    CodegenError, LinkError, LinkOptions, LinkedExecutable, compile_verified, link_objects,
};
use finch_diagnostics::{ColorMode, DiagnosticBag, DiagnosticEmitter, SourceMap};
use finch_lint::{LintConfig, analyze_modules, fixes::FixPlan};
use finch_mir::format_module;
use finch_sema::{
    ImportGraph, PackageInput, SemaConfig, SemaOutput, TypedPackage, check_loaded_package_for,
    check_package_for, target_env_for,
};
use finch_syntax::parse_with_target;

use crate::backend::{LoweredProgram, LoweringError, Product};
use crate::cli::{
    BuildArgs, CheckArgs, CliError, CompileOptions, DumpArgs, DumpStage, LintArgs, RunArgs,
    TestArgs,
};
use crate::live::ScopedDir;
use crate::project::{LoadedProject, ProjectError, ProjectKind, load_project, load_project_for};
use crate::runtime_locator::{RuntimeLocateError, RuntimeSearchConfig, locate_runtime_lib};
use crate::scaffold::ScaffoldError;
use crate::testing::TestCase;

/// Result of running `finchc check`.
#[derive(Debug)]
pub struct CheckOutcome {
    pub target: SupportedTarget,
    pub package_name: String,
    pub sema: SemaOutput,
}

/// Result of running `finchc lint`.
#[derive(Debug)]
pub struct LintOutcome {
    pub edits: String,
    pub target: SupportedTarget,
    pub package_name: String,
    pub source_map: SourceMap,
    pub diagnostics: DiagnosticBag,
    pub warning_count: usize,
    pub files_linted: usize,
}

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

/// Unified compiler driver error covering all pipeline phases.
#[derive(Debug)]
pub enum DriverError {
    Cli(CliError),
    Project(ProjectError),
    Bindgen(BindgenError),
    Diagnostics {
        source_map: SourceMap,
        diagnostics: DiagnosticBag,
    },
    MirLowering {
        source_map: SourceMap,
        diagnostics: DiagnosticBag,
    },
    Codegen(CodegenError),
    Link(LinkError),
    Runtime(RuntimeLocateError),
    Scaffold(ScaffoldError),
    UnknownLintRule(String),
    LintFix(String),
    Io {
        action: &'static str,
        path: PathBuf,
        source: std::io::Error,
    },
}

crate::wrap_errors!(DriverError {
    Cli(CliError),
    Bindgen(BindgenError),
    Codegen(CodegenError),
    Link(LinkError),
    Runtime(RuntimeLocateError),
    Scaffold(ScaffoldError),
});

impl From<ProjectError> for DriverError {
    fn from(err: ProjectError) -> Self {
        match err {
            ProjectError::Bindgen(b) => Self::Bindgen(b),
            other => Self::Project(other),
        }
    }
}

impl From<LoweringError> for DriverError {
    fn from(error: LoweringError) -> Self {
        Self::MirLowering {
            source_map: error.source_map,
            diagnostics: error.diagnostics,
        }
    }
}

impl DriverError {
    /// Say what failed at `path`, as in `failed to {action} {path}`.
    pub fn io(action: &'static str, path: &Path) -> impl FnOnce(std::io::Error) -> Self {
        move |source| Self::Io {
            action,
            path: path.to_path_buf(),
            source,
        }
    }

    /// Renders this error into deterministic plain-text or ANSI diagnostic output.
    pub fn render(&self, color: ColorMode) -> String {
        match self {
            Self::Diagnostics {
                source_map,
                diagnostics,
            }
            | Self::MirLowering {
                source_map,
                diagnostics,
            } => DiagnosticEmitter::new(source_map, color).render_bag(diagnostics),
            Self::Bindgen(err) => {
                let empty_map = SourceMap::new();
                let mut bag = DiagnosticBag::new();
                bag.emit(err.to_diagnostic());
                DiagnosticEmitter::new(&empty_map, color).render_bag(&bag)
            }
            Self::Cli(err) => format!("error: {err}\n"),
            Self::Project(err) => format!("error: {err}\n"),
            Self::Codegen(err) => format!("error: code generation failed: {err}\n"),
            Self::Link(err) => format!("error: linking failed: {err}\n"),
            Self::Runtime(err) => format!("error: {err}\n"),
            Self::Scaffold(err) => format!("error: {err}\n"),
            Self::LintFix(message) => format!("error: {message}\n"),
            Self::UnknownLintRule(rule) => unknown_lint_rule(rule),
            Self::Io {
                action,
                path,
                source,
            } => format!("error: failed to {action} `{}`: {source}\n", path.display()),
        }
    }
}

impl fmt::Display for DriverError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.render(ColorMode::Plain))
    }
}

impl std::error::Error for DriverError {}

/// Runs front-end parsing, `finch-bindgen` summary checking, and full `finch-sema`
/// analysis without emitting objects or invoking the linker (`finchc check`).
pub fn check(args: &CheckArgs) -> Result<CheckOutcome, DriverError> {
    check_path(args.path.as_deref(), args.target.as_deref())
}

fn check_path(path: Option<&Path>, target: Option<&str>) -> Result<CheckOutcome, DriverError> {
    let project = load_project(path, target)?;
    // A direct file check includes the file's inline examples and tests.
    let graph = if project.kind == ProjectKind::SingleFile {
        ImportGraph::Tests
    } else {
        ImportGraph::Production
    };
    check_loaded_project(&project, graph)
}

/// The error line of `finchc lint` and `finch lint` for a rule that does not exist.
pub fn unknown_lint_rule(rule: &str) -> String {
    format!("error: unknown lint rule `{rule}` passed to `--allow`\n")
}

/// Applies comma-separated `--allow <code_or_name>` rules onto `config`, returning
/// `Err(rule)` for the first unrecognized rule identifier.
pub fn apply_lint_allow_args(config: &mut LintConfig, allow: &[String]) -> Result<(), String> {
    for raw in allow {
        for token in raw.split(',') {
            let trimmed = token.trim();
            if trimmed.is_empty() {
                continue;
            }
            if !config.allow_by_name(trimmed) {
                return Err(trimmed.to_string());
            }
        }
    }
    Ok(())
}

/// Prepares and either previews (`dry_run`) or atomically writes and overlays (`fix`)
/// conservative `finch-lint` rewrites across `targets`.
pub fn apply_or_preview_lint_fixes(
    targets: &mut [(PackageInput, BTreeSet<String>)],
    fix: bool,
    dry_run: bool,
    config: &LintConfig,
) -> Result<String, String> {
    if !fix && !dry_run {
        return Ok(String::new());
    }
    let plan = FixPlan::prepare(targets.iter().map(|(input, files)| (input, files)), config)?;
    let report = plan.finish(dry_run)?;
    if plan.checks_edited_text(dry_run) {
        for (input, _) in targets {
            plan.overlay(input);
        }
    }
    Ok(report)
}

/// Loads, parses, type-checks, and lints `input` in a single parse pass: the
/// parsed `ast::SourceFile` trees that `finch_sema::check_loaded_package_for`
/// returns go to `finch_lint::analyze_modules` without re-parsing any file.
pub fn check_and_lint_retaining_asts(
    input: &PackageInput,
    target: SupportedTarget,
    graph: ImportGraph,
    config: &LintConfig,
    selected_files: &BTreeSet<String>,
) -> Result<(SourceMap, DiagnosticBag, DiagnosticBag), DriverError> {
    let (loaded, package, sema_bag) = check_loaded_package_for(input, SemaConfig { target }, graph);
    if sema_bag.has_errors() {
        return Err(DriverError::Diagnostics {
            source_map: loaded.source_map,
            diagnostics: sema_bag,
        });
    }

    let ast_by_id: BTreeMap<_, _> = loaded
        .modules
        .values()
        .flat_map(|m| &m.files)
        .map(|ast_file| (ast_file.file, ast_file))
        .collect();
    let selected_asts = loaded
        .source_map
        .files()
        .iter()
        .filter(|sf| selected_files.contains(sf.name()))
        .filter_map(|sf| ast_by_id.get(&sf.id()).copied());
    let lint_bag = analyze_modules(
        &package.modules,
        &package.conformances,
        &package.exit_summaries,
        &loaded.source_map,
        config,
        selected_asts,
    )
    .diagnostics;

    Ok((loaded.source_map, sema_bag, lint_bag))
}

/// Runs front-end parsing and semantic checking followed by `finch-lint` passes (`finchc lint`).
pub fn lint(args: &LintArgs) -> Result<LintOutcome, DriverError> {
    let project = load_project_for(
        args.path.as_deref(),
        args.target.as_deref(),
        ImportGraph::Tests,
    )?;
    let mut config = LintConfig::new()
        .with_extended(args.extended)
        .with_deny_warnings(args.deny_warnings)
        .with_target(project.target);
    apply_lint_allow_args(&mut config, &args.allow).map_err(DriverError::UnknownLintRule)?;

    let user_files: BTreeSet<String> = project
        .package_input
        .modules
        .iter()
        .filter(|m| {
            m.package_name
                .as_ref()
                .is_none_or(|name| *name == project.package_input.package_name)
        })
        .flat_map(|m| m.files.iter().map(|(name, _)| name.clone()))
        .collect();
    let files_linted = user_files.len();
    let package_name = project.package_input.package_name.clone();
    let mut targets = [(project.package_input, user_files)];
    let edits = apply_or_preview_lint_fixes(&mut targets, args.fix, args.dry_run, &config)
        .map_err(DriverError::LintFix)?;
    let [(package_input, selected_files)] = targets;

    let (source_map, mut diagnostics, lint_bag) = check_and_lint_retaining_asts(
        &package_input,
        project.target,
        ImportGraph::Tests,
        &config,
        &selected_files,
    )?;
    diagnostics.extend(lint_bag);
    diagnostics.sort_deterministic();
    let warning_count = diagnostics.warning_count();

    Ok(LintOutcome {
        edits,
        target: project.target,
        package_name,
        source_map,
        diagnostics,
        warning_count,
        files_linted,
    })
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
    let graph = if test_mode {
        ImportGraph::Tests
    } else {
        ImportGraph::Production
    };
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

    let product = if test_mode {
        Product::Tests
    } else {
        Product::Binary
    };
    let compiled_obj = product
        .lower(checked.sema, project.target, args.release)?
        .emit()?;

    // Locate `libfinch_rt.a`.
    let runtime_lib = locate_runtime_lib(&RuntimeSearchConfig {
        target: Some(project.target),
        explicit_path: args.runtime_lib.clone(),
        release: args.release,
        allow_cargo_build: true,
        ..Default::default()
    })?;

    // Compile any `[rust.*]` companion wrapper `staticlib` crates in `.finch-cache/`.
    let cache_dir = project.effective_cache_dir();
    let mut rust_archives = Vec::with_capacity(project.rust_deps.len());
    for rust_dep in &project.rust_deps {
        let archive = build_generated_wrapper_staticlib(
            &rust_dep.binding,
            project.target,
            &cache_dir,
            args.release,
        )?;
        rust_archives.push(archive);
    }

    // Determine output path & optional preserved `.o` path.
    let output_path = output
        .path
        .map_or_else(|| project.default_output_path(), Path::to_path_buf);
    let mut link_opts =
        LinkOptions::new(project.target, &output_path).with_runtime_lib(&runtime_lib);
    for archive in &rust_archives {
        link_opts = link_opts.with_extra_lib(archive);
    }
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
    let parent = options.output_path.parent();
    let parent = parent.filter(|parent| !parent.as_os_str().is_empty());
    let work = ScopedDir::create_in(parent.unwrap_or(Path::new(".")), ".finch-link-")?;
    Ok(link_objects(objects, options, work.path())?)
}

/// Returns what `finchc dump-ast`, `dump-hir`, `dump-mir` or `dump-clif` prints.
pub fn dump(stage: DumpStage, args: &DumpArgs) -> Result<String, DriverError> {
    match stage {
        DumpStage::Ast => dump_ast(args),
        DumpStage::Hir => dump_hir(args),
        DumpStage::Mir => dump_mir(args),
        DumpStage::Clif => dump_clif(args),
    }
}

/// Parses all source files in `args.path` and returns a deterministic AST dump
/// (`finchc dump-ast <path>`).
pub fn dump_ast(args: &DumpArgs) -> Result<String, DriverError> {
    let project = load_project(Some(&args.path), args.target.as_deref())?;
    let target_env = target_env_for(project.target);
    let mut source_map = SourceMap::new();
    let mut bag = DiagnosticBag::new();
    let mut out = String::new();

    for module in &project.package_input.modules {
        let _ = writeln!(out, "// === module {} ===", module.name);
        for (file_name, source) in &module.files {
            let file_id = source_map.add_file(file_name.clone(), source.clone());
            let ast = parse_with_target(file_id, source, target_env, &mut bag);
            let _ = writeln!(out, "// file: {file_name}");
            let _ = writeln!(out, "{ast:#?}");
        }
    }

    if bag.has_errors() {
        bag.sort_deterministic();
        return Err(DriverError::Diagnostics {
            source_map,
            diagnostics: bag,
        });
    }

    Ok(out)
}

/// Runs semantic checking on `args.path` and returns a deterministic typed HIR
/// dump (`finchc dump-hir <path>`).
pub fn dump_hir(args: &DumpArgs) -> Result<String, DriverError> {
    let checked = check_path(Some(&args.path), args.target.as_deref())?;
    Ok(format_typed_package_hir(&checked.sema.package))
}

fn lower_for_dump(args: &DumpArgs) -> Result<LoweredProgram, DriverError> {
    let checked = check_path(Some(&args.path), args.target.as_deref())?;
    // Dumps also accept a library fragment without a main declaration.
    let package = &checked.sema.package;
    let product = if package
        .modules
        .get(&package.root_module)
        .is_some_and(|m| m.functions.iter().any(|f| f.name == "main"))
    {
        Product::Binary
    } else {
        Product::Library
    };
    Ok(product.lower(checked.sema, checked.target, args.release)?)
}

/// Pretty-print the same verified MIR used by native builds.
pub fn dump_mir(args: &DumpArgs) -> Result<String, DriverError> {
    Ok(format_module(lower_for_dump(args)?.mir.as_module()))
}

/// Emit verified Cranelift IR for `finchc dump-clif`.
pub fn dump_clif(args: &DumpArgs) -> Result<String, DriverError> {
    let program = lower_for_dump(args)?;
    let compiled = compile_verified(&program.mir, &program.options.with_capture_clif(true))?;
    Ok(compiled.clif_ir.unwrap_or_default())
}

/// Check every module of a loaded project, its path dependencies included.
pub(crate) fn check_loaded_project(
    project: &LoadedProject,
    graph: ImportGraph,
) -> Result<CheckOutcome, DriverError> {
    let config = SemaConfig {
        target: project.target,
    };
    let sema = check_package_for(&project.package_input, config, graph);
    if !sema.is_ok() {
        return Err(DriverError::Diagnostics {
            source_map: sema.source_map,
            diagnostics: sema.diagnostics,
        });
    }
    Ok(CheckOutcome {
        target: project.target,
        package_name: project.package_input.package_name.clone(),
        sema,
    })
}

fn keep_object_path(output_path: &Path) -> PathBuf {
    let mut os = output_path.as_os_str().to_os_string();
    os.push(".o");
    PathBuf::from(os)
}

/// Formats a deterministic, human-readable HIR dump of a [`TypedPackage`].
pub fn format_typed_package_hir(pkg: &TypedPackage) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "package {} ({})", pkg.package_name, pkg.package_id);

    for hmod in pkg.modules.values() {
        let _ = writeln!(out, "\nmodule {} ({}) {{", hmod.name, hmod.id);

        for s in &hmod.structs {
            let vis = if s.vis.is_pub() { "pub " } else { "" };
            let facts = pkg.type_facts.get(&s.def_id);
            let send_tag = if facts.is_some_and(|f| f.is_send) {
                " [Send]"
            } else {
                ""
            };
            let _ = writeln!(out, "  {vis}struct {} ({}){send_tag} {{", s.name, s.def_id);
            for f in &s.fields {
                let fvis = if f.vis.is_pub() { "pub " } else { "" };
                let kw = if f.is_var { "var" } else { "let" };
                let _ = writeln!(out, "    {fvis}{kw} {}: {}", f.name, pkg.display_ty(&f.ty));
            }
            let _ = writeln!(out, "  }}");
        }

        for c in &hmod.classes {
            let vis = if c.vis.is_pub() { "pub " } else { "" };
            let _ = writeln!(out, "  {vis}class {} ({}) {{", c.name, c.def_id);
            for f in &c.fields {
                let fvis = if f.vis.is_pub() { "pub " } else { "" };
                let kw = if f.is_weak {
                    "weak var"
                } else if f.is_var {
                    "var"
                } else {
                    "let"
                };
                let _ = writeln!(out, "    {fvis}{kw} {}: {}", f.name, pkg.display_ty(&f.ty));
            }
            let _ = writeln!(out, "  }}");
        }

        for e in &hmod.enums {
            let vis = if e.vis.is_pub() { "pub " } else { "" };
            let _ = writeln!(out, "  {vis}enum {} ({}) {{", e.name, e.def_id);
            for case in &e.cases {
                if case.payload.is_empty() {
                    let _ = writeln!(out, "    case {} // tag {}", case.name, case.tag);
                } else {
                    let values = case.payload.iter().enumerate();
                    let tys: Vec<String> = values
                        .map(|(i, ty)| {
                            let default = case.default_at(i).map_or("", |_| " = ...");
                            format!("{}{default}", pkg.display_ty(ty))
                        })
                        .collect();
                    let _ = writeln!(
                        out,
                        "    case {}({}) // tag {}",
                        case.name,
                        tys.join(", "),
                        case.tag
                    );
                }
            }
            let _ = writeln!(out, "  }}");
        }

        for tr in &hmod.traits {
            let vis = if tr.vis.is_pub() { "pub " } else { "" };
            let _ = writeln!(out, "  {vis}trait {} ({}) {{", tr.name, tr.def_id);
            for a in &tr.assoc_types {
                let _ = writeln!(out, "    associatedtype {}", a.name);
            }
            for m in &tr.methods {
                format_hir_func(&mut out, pkg, m, "    ");
            }
            let _ = writeln!(out, "  }}");
        }

        for imp in &hmod.impls {
            let syn_tag = if imp.is_synthesized {
                " /* synthesized */"
            } else {
                ""
            };
            match imp.trait_def {
                Some(tdef) => {
                    let _ = writeln!(
                        out,
                        "  impl {} for {}{syn_tag} {{",
                        pkg.def_name(tdef),
                        pkg.display_ty(&imp.target_ty)
                    );
                }
                None => {
                    let _ = writeln!(out, "  impl {}{syn_tag} {{", pkg.display_ty(&imp.target_ty));
                }
            }
            for m in &imp.methods {
                format_hir_func(&mut out, pkg, m, "    ");
            }
            let _ = writeln!(out, "  }}");
        }

        for f in &hmod.functions {
            format_hir_func(&mut out, pkg, f, "  ");
        }

        let _ = writeln!(out, "}}");
    }

    out
}

fn format_hir_func(
    out: &mut String,
    pkg: &TypedPackage,
    f: &finch_sema::HirFunction,
    indent: &str,
) {
    let vis = if f.vis.is_pub() { "pub " } else { "" };
    let test_attr = if f.is_test { "@Test " } else { "" };
    let static_kw = if f.is_static { "static " } else { "" };
    let params: Vec<String> = f
        .params
        .iter()
        .map(|p| {
            let label = match &p.ext_label {
                None => format!("_ {}", p.int_name),
                Some(l) if l == &p.int_name => l.clone(),
                Some(l) => format!("{l} {}", p.int_name),
            };
            let requirement = if p.is_sending {
                " /* caller moves */"
            } else {
                ""
            };
            format!("{label}: {}{requirement}", pkg.display_ty(&p.ty))
        })
        .collect();
    let _ = writeln!(
        out,
        "{indent}{test_attr}{vis}{static_kw}func {}({}) -> {} // {}",
        f.name,
        params.join(", "),
        pkg.display_ty(&f.ret_ty),
        f.def_id
    );
    if let Some(body) = &f.body {
        let _ = writeln!(
            out,
            "{indent}  // locals: {}, stmts: {}",
            f.locals.len(),
            body.stmts.len()
        );
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod lint_tests {
    use std::fs;

    use crate::cli::{Command, parse_args};
    use crate::driver::lint;

    #[test]
    fn finchc_lint_parses_and_reports_warnings() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("demo.finch");
        fs::write(
            &file,
            "func main() {\n    var unusedMut = 7\n    print(unusedMut)\n}\n",
        )
        .unwrap();

        let Command::Lint(args) =
            parse_args(["lint", "-D", "warnings", file.to_str().unwrap()]).unwrap()
        else {
            panic!("expected Command::Lint");
        };
        assert!(args.deny_warnings);
        let outcome = lint(&args).unwrap();
        assert_eq!(outcome.warning_count, 1);
        assert_eq!(outcome.files_linted, 1);

        let Command::Lint(allow_args) = parse_args([
            "lint",
            "--allow",
            "never-mutated-var",
            file.to_str().unwrap(),
        ])
        .unwrap() else {
            panic!("expected Command::Lint");
        };
        let clean = lint(&allow_args).unwrap();
        assert_eq!(clean.warning_count, 0);
    }

    /// The lint path gets the one diagnostic for a copy of a library from
    /// the check itself, where it used to check the package a second time.
    #[test]
    #[cfg_attr(miri, ignore = "reads the standard library from the file system")]
    fn lint_of_a_copied_library_reports_the_one_checkout_diagnostic() {
        use std::collections::BTreeSet;
        use std::path::Path;

        use super::{DriverError, check_and_lint_retaining_asts};
        use finch_sema::{ImportGraph, load_directory_input};

        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../stdlib/bignum");
        let mut input = load_directory_input(&dir, "bignum").unwrap();
        for (path, _) in &mut input.modules[0].files {
            let file = Path::new(path).file_name().unwrap().to_str().unwrap();
            *path = format!("other/stdlib/bignum/{file}");
        }
        let refused = check_and_lint_retaining_asts(
            &input,
            finch_abi::SupportedTarget::MacOsArm64,
            ImportGraph::Tests,
            &finch_lint::LintConfig::new(),
            &BTreeSet::new(),
        );
        let Err(DriverError::Diagnostics {
            source_map,
            diagnostics,
        }) = refused
        else {
            panic!("a copied library must be refused");
        };
        let [only] = diagnostics.diagnostics() else {
            panic!("expected one diagnostic: {:#?}", diagnostics.diagnostics());
        };
        assert_eq!(only.code.unwrap().0, "E0206");
        let span = only.primary_span().unwrap();
        assert!(source_map.snippet(span).unwrap().starts_with("rt_bignum_"));
    }

    #[test]
    fn finchc_lint_fails_on_type_error() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("bad.finch");
        fs::write(&file, "func main() {\n    let x: Int = true\n}\n").unwrap();

        let Command::Lint(args) = parse_args(["lint", file.to_str().unwrap()]).unwrap() else {
            panic!("expected Command::Lint");
        };
        assert!(lint(&args).is_err());
    }
}
