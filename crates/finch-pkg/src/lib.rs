//! Cargo-style Finch project manager, workspace & shared Finch crate linker,
//! scoped test runner, formatter CLI, and `finch` executable driver.

pub mod cli;
pub mod fmt_cmd;
pub mod linker;
pub mod lint_cmd;
pub mod manifest;
pub mod metadata;
pub mod scaffold;
pub mod test_runner;
pub mod tree;
pub mod workspace;

#[cfg(any(kani, feature = "kani-check"))]
mod kani_proofs;

use core::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command as ProcessCommand;

use finch_diagnostics::ColorMode;

pub use cli::{
    BuildArgs, CheckArgs, CleanArgs, CliError, Command, DoctestArgs, FmtArgs, InitArgs, LintArgs,
    LspArgs, NewArgs, RunArgs, TestArgs, TreeArgs, parse_args, render_help,
};
pub use fmt_cmd::{FmtCmdError, FmtOptions, FmtOutcome, run_fmt};
pub use linker::{
    BuildConfig, BuildError, BuildReport, BuiltBinary, BuiltLibrary, CheckReport, PackageMetaFile,
    ResolvedRustBinding, TargetFilter, build_single_binary, build_workspace_packages,
    check_workspace_packages,
};
pub use lint_cmd::{LintCmdError, LintOptions, LintOutcome, print_lint_outcome, run_lint};
pub use manifest::{
    MANIFEST_FILE_NAME, ManifestError, PkgDependencySpec, PkgDetailedDep, RawManifest,
    WorkspaceDependencySpec, WorkspaceDetailedDep, WorkspaceSection, find_enclosing_workspace,
    find_nearest_manifest, is_valid_package_name, locate_manifest,
};
pub use scaffold::{
    ScaffoldError, ScaffoldOutcome, TemplateKind, create_new_package, init_existing_package,
};
pub use test_runner::{
    FilteredSource, SuiteResult, TestRunOptions, TestStripMode, TestSummary,
    filter_test_attributes, run_workspace_tests,
};
pub use tree::render_workspace_tree;
pub use workspace::{
    BinTarget, CACHE_DIR_NAME, IntegrationTestTarget, LibTarget, PackageInfo, PackageTargets,
    ResolvedDepEdge, Workspace, WorkspaceError, discover_package_targets,
};

/// Returns the version banner printed by `finch --version`.
pub fn version_string() -> &'static str {
    concat!("finch ", env!("CARGO_PKG_VERSION"))
}

/// Top-level execution error for `finch` CLI commands.
#[derive(Debug)]
pub enum AppError {
    Cli(CliError),
    Scaffold(ScaffoldError),
    Workspace(WorkspaceError),
    Build(BuildError),
    Doctest(finchc::DriverError),
    Fmt(FmtCmdError),
    Lint(LintCmdError),
    LspNotFound {
        searched: Vec<PathBuf>,
    },
    Io {
        action: &'static str,
        path: PathBuf,
        source: std::io::Error,
    },
}

impl From<CliError> for AppError {
    fn from(err: CliError) -> Self {
        Self::Cli(err)
    }
}

impl From<ScaffoldError> for AppError {
    fn from(err: ScaffoldError) -> Self {
        Self::Scaffold(err)
    }
}

impl From<WorkspaceError> for AppError {
    fn from(err: WorkspaceError) -> Self {
        Self::Workspace(err)
    }
}

impl From<BuildError> for AppError {
    fn from(err: BuildError) -> Self {
        Self::Build(err)
    }
}

impl From<finchc::DriverError> for AppError {
    fn from(err: finchc::DriverError) -> Self {
        Self::Doctest(err)
    }
}

impl From<FmtCmdError> for AppError {
    fn from(err: FmtCmdError) -> Self {
        Self::Fmt(err)
    }
}

impl From<LintCmdError> for AppError {
    fn from(err: LintCmdError) -> Self {
        Self::Lint(err)
    }
}

impl AppError {
    /// Renders this error into plain or ANSI text suitable for stderr.
    pub fn render(&self, color: ColorMode) -> String {
        match self {
            Self::Cli(err) => format!("error: {err}\n"),
            Self::Scaffold(err) => format!("error: {err}\n"),
            Self::Workspace(err) => format!("error: {err}\n"),
            Self::Build(err) => err.render(color),
            Self::Doctest(err) => err.render(color),
            Self::Fmt(err) => format!("{err}"),
            Self::Lint(err) => err.render(color),
            Self::LspNotFound { searched } => {
                let mut msg = String::from("error: could not locate `finch-lsp` executable\n");
                if !searched.is_empty() {
                    msg.push_str("searched:\n");
                    for p in searched {
                        msg.push_str(&format!("  - {}\n", p.display()));
                    }
                }
                msg.push_str("hint: build or install `finch-lsp` (`cargo install --path crates/finch-lsp`) or place it on PATH\n");
                msg
            }
            Self::Io {
                action,
                path,
                source,
            } => format!("error: failed to {action} `{}`: {source}\n", path.display()),
        }
    }
}

impl fmt::Display for AppError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.render(ColorMode::Plain))
    }
}

impl std::error::Error for AppError {}

/// Executes a parsed [`Command`] from `cwd`, returning the process exit code.
pub fn execute_command(cmd: Command, cwd: &Path, color: ColorMode) -> Result<i32, AppError> {
    match cmd {
        Command::Version => {
            println!("{}", version_string());
            Ok(0)
        }
        Command::Help(topic) => {
            print!("{}", render_help(topic.as_deref()));
            Ok(0)
        }
        Command::New(args) => {
            let target_dir = if args.path.is_absolute() {
                args.path
            } else {
                cwd.join(&args.path)
            };
            let outcome = create_new_package(&target_dir, args.kind, args.name.as_deref())?;
            let kind_label = match outcome.kind {
                TemplateKind::Bin => "binary (application)",
                TemplateKind::Lib => "library",
            };
            eprintln!(
                "     Created {kind_label} `{}` package at {}",
                outcome.package_name,
                outcome.root_dir.display()
            );
            Ok(0)
        }
        Command::Init(args) => {
            let target_dir = match args.path {
                Some(p) if p.is_absolute() => p,
                Some(p) => cwd.join(p),
                None => cwd.to_path_buf(),
            };
            let outcome = init_existing_package(&target_dir, args.kind, args.name.as_deref())?;
            let kind_label = match outcome.kind {
                TemplateKind::Bin => "binary (application)",
                TemplateKind::Lib => "library",
            };
            eprintln!(
                "     Created {kind_label} `{}` package in {}",
                outcome.package_name,
                outcome.root_dir.display()
            );
            Ok(0)
        }
        Command::Check(args) => {
            let ws =
                Workspace::discover(cwd, args.manifest_path.as_deref(), args.target.as_deref())?;
            let selected = ws.select_packages(args.package.as_deref(), args.workspace)?;
            let cfg = BuildConfig {
                release: args.release,
                verbose: args.verbose,
                runtime_lib: None,
            };
            let _ = check_workspace_packages(&ws, &selected, &cfg)?;
            eprintln!("    Finished `{}` profile check", cfg.profile_dir_name());
            Ok(0)
        }
        Command::Build(args) => {
            let ws =
                Workspace::discover(cwd, args.manifest_path.as_deref(), args.target.as_deref())?;
            let selected = ws.select_packages(args.package.as_deref(), args.workspace)?;
            let cfg = BuildConfig {
                release: args.release,
                verbose: args.verbose,
                runtime_lib: args.runtime_lib,
            };
            let filter = TargetFilter {
                lib_only: args.lib,
                bins_only: args.bins,
                specific_bin: args.bin,
            };
            let _ = build_workspace_packages(&ws, &selected, &filter, &cfg)?;
            eprintln!(
                "    Finished `{}` profile target(s)",
                cfg.profile_dir_name()
            );
            Ok(0)
        }
        Command::Run(args) => {
            let ws =
                Workspace::discover(cwd, args.manifest_path.as_deref(), args.target.as_deref())?;
            let (pkg, bin) = ws.resolve_run_target(args.package.as_deref(), args.bin.as_deref())?;
            let cfg = BuildConfig {
                release: args.release,
                verbose: args.verbose,
                runtime_lib: args.runtime_lib,
            };
            let built = build_single_binary(&ws, pkg, bin, &cfg)?;
            eprintln!("     Running `{}`", built.binary_path.display());

            let status = ProcessCommand::new(&built.binary_path)
                .args(&args.app_args)
                .status()
                .map_err(|source| AppError::Io {
                    action: "execute compiled binary",
                    path: built.binary_path.clone(),
                    source,
                })?;
            Ok(status.code().unwrap_or(1))
        }
        Command::Test(args) => {
            let ws =
                Workspace::discover(cwd, args.manifest_path.as_deref(), args.target.as_deref())?;
            let selected = ws.select_packages(args.package.as_deref(), args.workspace)?;
            let cfg = BuildConfig {
                release: args.release,
                verbose: args.verbose,
                runtime_lib: args.runtime_lib,
            };
            let opts = TestRunOptions {
                workers: args.workers,
                lib_only: args.lib,
                specific_integration_test: args.test,
                name_filter: args.filter,
            };
            let ws = ws.with_dev_dependencies(&selected)?;
            let summary = run_workspace_tests(&ws, &selected, &opts, &cfg)?;
            if summary.all_passed() { Ok(0) } else { Ok(1) }
        }
        Command::Interpret(mut args) => {
            args.path = Some(cwd.join(args.path.unwrap_or_else(|| "finch.toml".into())));
            Ok(finchc::interpret::execute(&args, color)?)
        }
        Command::Doctest(args) => {
            if args.mdbook_preprocessor {
                if args.mdbook_supports_renderer.is_some() {
                    return Ok(0);
                }
                let code =
                    finchc::run_mdbook_preprocessor(args.target.as_deref(), args.release, color)?;
                return Ok(i32::from(code));
            }
            let resolved_path = args
                .path
                .map(|p| if p.is_absolute() { p } else { cwd.join(p) });
            let report = finchc::run_doctests(
                &finchc::DoctestOptions {
                    path: resolved_path,
                    run: args.run,
                    release: args.release,
                    runtime_lib: args.runtime_lib,
                    target: args.target,
                    filter: args.filter,
                },
                color,
            )?;
            print!("{}", report.render());
            if report.all_passed() { Ok(0) } else { Ok(1) }
        }
        Command::Fmt(args) => {
            let opts = FmtOptions {
                check: args.check,
                package: args.package,
                workspace: args.workspace,
                manifest_path: args.manifest_path,
                paths: args.paths,
                verbose: args.verbose,
            };
            let outcome = run_fmt(cwd, &opts, color)?;
            if args.check && outcome.files_changed > 0 {
                Ok(1)
            } else {
                Ok(0)
            }
        }
        Command::Lint(args) => {
            let opts = LintOptions {
                deny_warnings: args.deny_warnings,
                allow: args.allow,
                package: args.package,
                workspace: args.workspace,
                manifest_path: args.manifest_path,
                target: args.target,
                target_path: args.target_path,
            };
            let outcome = run_lint(cwd, &opts, color)?;
            print_lint_outcome(&outcome);
            if args.deny_warnings && outcome.warning_count > 0 {
                Ok(1)
            } else {
                Ok(0)
            }
        }
        Command::Metadata(args) => {
            let ws = Workspace::discover(cwd, args.manifest_path.as_deref(), None)?;
            let members = ws.members.clone();
            let ws = ws.with_dev_dependencies(&members)?;
            metadata::write(&ws, args.release, std::io::stdout().lock()).map_err(|source| {
                AppError::Io {
                    action: "write workspace metadata for",
                    path: ws.root_dir.clone(),
                    source,
                }
            })?;
            Ok(0)
        }
        Command::Tree(args) => {
            let ws = Workspace::discover(cwd, args.manifest_path.as_deref(), None)?;
            let selected = ws.select_packages(args.package.as_deref(), false)?;
            let ws = ws.with_dev_dependencies(&selected)?;
            let rendered = render_workspace_tree(&ws, args.package.as_deref())?;
            print!("{rendered}");
            Ok(0)
        }
        Command::Clean(args) => {
            let ws = Workspace::discover(cwd, args.manifest_path.as_deref(), None)?;
            let mut removed_any = false;
            for dir in [&ws.target_dir, &ws.cache_dir] {
                if dir.exists() {
                    fs::remove_dir_all(dir).map_err(|source| AppError::Io {
                        action: "remove build artifact directory",
                        path: dir.clone(),
                        source,
                    })?;
                    removed_any = true;
                    if args.verbose {
                        eprintln!("     Removed {}", dir.display());
                    }
                }
            }
            if !removed_any && args.verbose {
                eprintln!("     Clean (no build artifacts present)");
            }
            Ok(0)
        }
        Command::Lsp(args) => run_lsp(&args.forward_args),
    }
}

/// Locates and executes `finch-lsp` from the sibling directory of `finch`,
/// `~/.cargo/bin/finch-lsp`, or `PATH`, forwarding arguments and stdio.
pub fn run_lsp(forward_args: &[String]) -> Result<i32, AppError> {
    let mut searched = Vec::new();
    let exe_name = "finch-lsp";

    // 1. Sibling next to the current `finch` executable.
    let mut resolved: Option<PathBuf> = None;
    if let Ok(cur_exe) = std::env::current_exe()
        && let Some(dir) = cur_exe.parent()
    {
        let sibling = dir.join(exe_name);
        if sibling.is_file() {
            resolved = Some(sibling);
        } else {
            searched.push(sibling);
        }
    }

    // 2. `~/.cargo/bin/finch-lsp`.
    if resolved.is_none()
        && let Some(home) = std::env::var_os("HOME")
    {
        let cargo_bin = PathBuf::from(home)
            .join(".cargo")
            .join("bin")
            .join(exe_name);
        if cargo_bin.is_file() {
            resolved = Some(cargo_bin);
        } else {
            searched.push(cargo_bin);
        }
    }

    // 3. `PATH`.
    if resolved.is_none()
        && let Some(path_var) = std::env::var_os("PATH")
    {
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join(exe_name);
            if candidate.is_file() {
                resolved = Some(candidate);
                break;
            }
        }
    }

    let Some(lsp_bin) = resolved else {
        return Err(AppError::LspNotFound { searched });
    };

    let status = ProcessCommand::new(&lsp_bin)
        .args(forward_args)
        .status()
        .map_err(|source| AppError::Io {
            action: "launch `finch-lsp`",
            path: lsp_bin,
            source,
        })?;
    Ok(status.code().unwrap_or(1))
}
