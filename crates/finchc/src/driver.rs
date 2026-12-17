//! End-to-end Finch compiler pipeline orchestrator (`check`, `build`, `run`,
//! `test`, `dump-ast`, `dump-hir`, `dump-mir`, `dump-clif`).
//!
//! Pipeline stages (`guide/src/json-and-rust-interop.md#importing-rust-crates-via-finchtoml`, `guide/src/getting-started.md#running-single-file-scripts-with-finchc`; compiler architecture in historical design archive `book/compiler.md` and `book/plan.md`):
//! 1. Target validation (`SupportedTarget`) upfront.
//! 2. Project loading & `finch-bindgen` summary generation (`[rust.*]`).
//! 3. `finch_sema::check_package` (halts immediately on error without emitting
//!    or linking any object!).
//! 4. `.finch-cache/` `.meta` summary recording & invalidation tracking.
//! 5. `finch_mir::lower_typed_package` (`LowerOptions { debug_assertions: !release,
//!    optimize: release, test_mode }`).
//! 6. `finch_codegen::compile_module` -> native Mach-O / ELF object.
//! 7. `runtime_locator` + `finch-bindgen::build_generated_wrapper_staticlib` ->
//!    `finch_codegen::link_executable`.

use core::fmt::{self, Write as _};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use finch_abi::SupportedTarget;
use finch_bindgen::{BindgenError, build_generated_wrapper_staticlib};
use finch_codegen::{
    CodegenError, CodegenOptions, LinkError, LinkOptions, LinkedExecutable, OptLevel,
    compile_module, dump_clif_with_options, link_executable,
};
use finch_diagnostics::{ColorMode, DiagnosticBag, DiagnosticEmitter, SourceMap};
use finch_lint::{LintConfig, lint_checked_package};
use finch_mir::{LowerOptions, format_module, lower_typed_package};
use finch_sema::{SemaConfig, SemaOutput, TypedPackage, check_package};
use finch_syntax::{TargetEnv, parse_with_target};

use crate::cache::{CacheError, CacheUpdateReport, MetaCache};
use crate::cli::{
    BuildArgs, CheckArgs, CliError, DumpArgs, DumpMirArgs, LintArgs, RunArgs, TestArgs,
};
use crate::project::{LoadedProject, ProjectError, load_project};
use crate::runtime_locator::{RuntimeLocateError, RuntimeSearchConfig, locate_runtime_lib};
use crate::scaffold::ScaffoldError;

/// Result of running `finchc check`.
#[derive(Debug)]
pub struct CheckOutcome {
    pub target: SupportedTarget,
    pub package_name: String,
    pub sema: SemaOutput,
    pub cache_report: Option<CacheUpdateReport>,
}

/// Result of running `finchc lint`.
#[derive(Debug)]
pub struct LintOutcome {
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
    pub target: SupportedTarget,
    pub linked: LinkedExecutable,
    pub runtime_lib: PathBuf,
    pub rust_archives: Vec<PathBuf>,
    pub cache_report: Option<CacheUpdateReport>,
}

/// Result of executing a built Finch binary (`finchc run` or `finchc test`).
#[derive(Debug, Clone)]
pub struct RunOutcome {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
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
    Cache(CacheError),
    UnknownLintRule(String),
    Io {
        action: &'static str,
        path: PathBuf,
        source: std::io::Error,
    },
}

impl From<CliError> for DriverError {
    fn from(err: CliError) -> Self {
        Self::Cli(err)
    }
}

impl From<ProjectError> for DriverError {
    fn from(err: ProjectError) -> Self {
        match err {
            ProjectError::Bindgen(b) => Self::Bindgen(b),
            other => Self::Project(other),
        }
    }
}

impl From<BindgenError> for DriverError {
    fn from(err: BindgenError) -> Self {
        Self::Bindgen(err)
    }
}

impl From<CodegenError> for DriverError {
    fn from(err: CodegenError) -> Self {
        Self::Codegen(err)
    }
}

impl From<LinkError> for DriverError {
    fn from(err: LinkError) -> Self {
        Self::Link(err)
    }
}

impl From<RuntimeLocateError> for DriverError {
    fn from(err: RuntimeLocateError) -> Self {
        Self::Runtime(err)
    }
}

impl From<ScaffoldError> for DriverError {
    fn from(err: ScaffoldError) -> Self {
        Self::Scaffold(err)
    }
}

impl From<CacheError> for DriverError {
    fn from(err: CacheError) -> Self {
        Self::Cache(err)
    }
}

impl DriverError {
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
            Self::Cache(err) => format!("error: {err}\n"),
            Self::UnknownLintRule(rule) => {
                format!("error: unknown lint rule `{rule}` passed to `--allow`\n")
            }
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
    let project = load_project(args.path.as_deref(), args.target.as_deref())?;
    check_loaded_project(&project, !args.no_cache)
}

/// Runs front-end parsing and semantic checking followed by `finch-lint` passes (`finchc lint`).
pub fn lint(args: &LintArgs) -> Result<LintOutcome, DriverError> {
    let project = load_project(args.path.as_deref(), args.target.as_deref())?;
    let mut config = LintConfig::new()
        .with_deny_warnings(args.deny_warnings)
        .with_target(project.target);
    for raw in &args.allow {
        for token in raw.split(',') {
            let trimmed = token.trim();
            if trimmed.is_empty() {
                continue;
            }
            if !config.allow_by_name(trimmed) {
                return Err(DriverError::UnknownLintRule(trimmed.to_string()));
            }
        }
    }

    let user_files: std::collections::BTreeSet<String> = project
        .package_input
        .modules
        .iter()
        .flat_map(|m| m.files.iter().map(|(name, _)| name.clone()))
        .collect();
    let checked = check_loaded_project(&project, false)?;
    let files_linted = user_files.len();
    let mut diagnostics = checked.sema.diagnostics;
    let lint_bag = lint_checked_package(
        &checked.sema.package,
        &checked.sema.source_map,
        &config,
        Some(&user_files),
    );
    diagnostics.extend(lint_bag);
    diagnostics.sort_deterministic();
    let warning_count = diagnostics.warning_count();

    Ok(LintOutcome {
        target: checked.target,
        package_name: checked.package_name,
        source_map: checked.sema.source_map,
        diagnostics,
        warning_count,
        files_linted,
    })
}

/// Runs the full compilation pipeline and links a standalone executable (`finchc build`).
pub fn build(args: &BuildArgs, test_mode: bool) -> Result<BuildOutcome, DriverError> {
    let project = load_project(args.path.as_deref(), args.target.as_deref())?;
    let checked = check_loaded_project(&project, !args.no_cache)?;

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

    // Lower typed HIR -> verified MIR.
    let lower_opts = LowerOptions {
        debug_assertions: !args.release,
        optimize: args.release,
        test_mode,
    };
    let mir_module = lower_typed_package(&checked.sema.package, &lower_opts).map_err(|bag| {
        DriverError::MirLowering {
            source_map: checked.sema.source_map,
            diagnostics: bag,
        }
    })?;

    // Compile verified MIR -> native Mach-O / ELF object via Cranelift.
    let opt_level = if args.release {
        OptLevel::Speed
    } else {
        OptLevel::None
    };
    let cg_opts = CodegenOptions::for_target(project.target).with_opt_level(opt_level);
    let compiled_obj = compile_module(&mir_module, &cg_opts)?;

    // Locate `libfinch_rt.a`.
    let runtime_lib = locate_runtime_lib(&RuntimeSearchConfig {
        explicit_path: args.runtime_lib.clone(),
        env_override: None,
        exe_path_override: None,
        workspace_search_start: None,
        release: args.release,
        allow_cargo_build: true,
    })?;

    // Compile any `[rust.*]` companion wrapper `staticlib` crates in `.finch-cache/`.
    let cache_dir = project.effective_cache_dir();
    let mut rust_archives = Vec::with_capacity(project.rust_deps.len());
    for rust_dep in &project.rust_deps {
        let archive = build_generated_wrapper_staticlib(
            &rust_dep.binding,
            &rust_dep.manifest_dir,
            &rust_dep.config,
            project.target,
            &cache_dir,
            args.release,
        )?;
        rust_archives.push(archive);
    }

    // Determine output path & optional preserved `.o` path.
    let output_path = args
        .output
        .clone()
        .unwrap_or_else(|| project.default_output_path());
    let mut link_opts =
        LinkOptions::new(project.target, &output_path).with_runtime_lib(&runtime_lib);
    for archive in &rust_archives {
        link_opts = link_opts.with_extra_lib(archive);
    }
    if args.keep_obj {
        let obj_path = keep_object_path(&output_path);
        link_opts = link_opts.with_keep_object(obj_path);
    }

    let linked = link_executable(&compiled_obj, &link_opts)?;

    Ok(BuildOutcome {
        target: project.target,
        linked,
        runtime_lib,
        rust_archives,
        cache_report: checked.cache_report,
    })
}

/// Builds a Finch file or package to a temporary executable and executes it,
/// streaming stdout/stderr directly to the parent terminal (`finchc run`).
pub fn run_interactive(args: &RunArgs) -> Result<i32, DriverError> {
    let tmp = TempRunDir::new("finchc-run")?;
    let bin_path = tmp.path().join("finch_app");
    let build_args = BuildArgs {
        path: args.path.clone(),
        output: Some(bin_path),
        release: args.release,
        keep_obj: false,
        runtime_lib: args.runtime_lib.clone(),
        target: args.target.clone(),
        no_cache: args.no_cache,
    };
    let outcome = build(&build_args, false)?;

    let status = Command::new(&outcome.linked.output_path)
        .args(&args.app_args)
        .status()
        .map_err(|source| DriverError::Io {
            action: "execute compiled binary",
            path: outcome.linked.output_path.clone(),
            source,
        })?;
    Ok(status.code().unwrap_or(1))
}

/// Builds and runs a Finch binary while capturing stdout, stderr, and exit code
/// (ideal for programmatic integration tests).
pub fn run_captured(args: &RunArgs) -> Result<RunOutcome, DriverError> {
    let tmp = TempRunDir::new("finchc-run")?;
    let bin_path = tmp.path().join("finch_app");
    let build_args = BuildArgs {
        path: args.path.clone(),
        output: Some(bin_path),
        release: args.release,
        keep_obj: false,
        runtime_lib: args.runtime_lib.clone(),
        target: args.target.clone(),
        no_cache: args.no_cache,
    };
    let outcome = build(&build_args, false)?;

    let output = Command::new(&outcome.linked.output_path)
        .args(&args.app_args)
        .output()
        .map_err(|source| DriverError::Io {
            action: "execute compiled binary",
            path: outcome.linked.output_path.clone(),
            source,
        })?;
    Ok(RunOutcome {
        exit_code: output.status.code().unwrap_or(1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    })
}

/// Builds and runs `@Test` suites (`finchc test`).
pub fn test_interactive(args: &TestArgs) -> Result<i32, DriverError> {
    let tmp = TempRunDir::new("finchc-test")?;
    let bin_path = tmp.path().join("finch_tests");
    let build_args = BuildArgs {
        path: args.path.clone(),
        output: Some(bin_path),
        release: args.release,
        keep_obj: false,
        runtime_lib: args.runtime_lib.clone(),
        target: args.target.clone(),
        no_cache: args.no_cache,
    };
    let outcome = build(&build_args, true)?;

    let status = Command::new(&outcome.linked.output_path)
        .status()
        .map_err(|source| DriverError::Io {
            action: "execute test binary",
            path: outcome.linked.output_path.clone(),
            source,
        })?;
    Ok(status.code().unwrap_or(1))
}

struct TempRunDir {
    path: PathBuf,
}

impl TempRunDir {
    fn new(prefix: &str) -> Result<Self, DriverError> {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let pid = std::process::id();
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("{prefix}-{pid}-{seq}"));
        fs::create_dir_all(&dir).map_err(|source| DriverError::Io {
            action: "create temporary run directory",
            path: dir.clone(),
            source,
        })?;
        Ok(Self { path: dir })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempRunDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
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
    let check_args = CheckArgs {
        path: Some(args.path.clone()),
        target: args.target.clone(),
        no_cache: true,
    };
    let checked = check(&check_args)?;
    Ok(format_typed_package_hir(&checked.sema.package))
}

/// Runs semantic checking and MIR lowering on `args.path` and returns the
/// pretty-printed MIR dump (`finchc dump-mir <path>`).
pub fn dump_mir(args: &DumpMirArgs) -> Result<String, DriverError> {
    let check_args = CheckArgs {
        path: Some(args.path.clone()),
        target: args.target.clone(),
        no_cache: true,
    };
    let checked = check(&check_args)?;
    let lower_opts = LowerOptions {
        debug_assertions: !args.release,
        optimize: args.release,
        test_mode: false,
    };
    let mir_module = lower_typed_package(&checked.sema.package, &lower_opts).map_err(|bag| {
        DriverError::MirLowering {
            source_map: checked.sema.source_map,
            diagnostics: bag,
        }
    })?;
    Ok(format_module(&mir_module))
}

/// Runs semantic checking, MIR lowering, and Cranelift lowering on `args.path`
/// and returns the verified CLIF IR dump (`finchc dump-clif <path>`).
pub fn dump_clif(args: &DumpMirArgs) -> Result<String, DriverError> {
    let check_args = CheckArgs {
        path: Some(args.path.clone()),
        target: args.target.clone(),
        no_cache: true,
    };
    let checked = check(&check_args)?;
    let lower_opts = LowerOptions {
        debug_assertions: !args.release,
        optimize: args.release,
        test_mode: false,
    };
    let mir_module = lower_typed_package(&checked.sema.package, &lower_opts).map_err(|bag| {
        DriverError::MirLowering {
            source_map: checked.sema.source_map,
            diagnostics: bag,
        }
    })?;
    let opt_level = if args.release {
        OptLevel::Speed
    } else {
        OptLevel::None
    };
    let cg_opts = CodegenOptions::for_target(checked.target)
        .with_opt_level(opt_level)
        .with_capture_clif(true);
    let clif = dump_clif_with_options(&mir_module, &cg_opts)?;
    Ok(clif)
}

fn check_loaded_project(
    project: &LoadedProject,
    use_cache: bool,
) -> Result<CheckOutcome, DriverError> {
    let sema = check_package(
        &project.package_input,
        SemaConfig {
            target: project.target,
        },
    );
    if !sema.is_ok() {
        return Err(DriverError::Diagnostics {
            source_map: sema.source_map,
            diagnostics: sema.diagnostics,
        });
    }

    let cache_report = if use_cache && let Some(cache_dir) = &project.cache_dir {
        let cache = MetaCache::new(cache_dir);
        Some(cache.record_typed_package(
            &sema.package,
            &project.package_input.modules,
            &project.external_fingerprints,
            project.target,
        )?)
    } else {
        None
    };

    Ok(CheckOutcome {
        target: project.target,
        package_name: project.package_input.package_name.clone(),
        sema,
        cache_report,
    })
}

fn keep_object_path(output_path: &Path) -> PathBuf {
    let mut os = output_path.as_os_str().to_os_string();
    os.push(".o");
    PathBuf::from(os)
}

fn target_env_for(target: SupportedTarget) -> TargetEnv<'static> {
    match target {
        SupportedTarget::MacOsArm64 => TargetEnv {
            os: "macOS",
            arch: "arm64",
        },
        SupportedTarget::LinuxArm64 => TargetEnv {
            os: "Linux",
            arch: "arm64",
        },
        SupportedTarget::LinuxX86_64 => TargetEnv {
            os: "Linux",
            arch: "x86_64",
        },
    }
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
                    let tys: Vec<String> = case.payload.iter().map(|t| pkg.display_ty(t)).collect();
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
            let send = if p.is_sending { "sending " } else { "" };
            format!("{label}: {send}{}", pkg.display_ty(&p.ty))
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
