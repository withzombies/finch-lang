//! Cargo-style Finch project manager, workspace & shared Finch crate linker,
//! scoped test runner, formatter CLI, and `finch` executable driver.

mod api_check;
mod archive;
pub mod cli;
pub mod edit;
pub mod fetch;
pub mod fmt_cmd;
pub mod linker;
pub mod lint_cmd;
pub mod manifest;
pub mod metadata;
mod packed;
pub mod publish;
pub mod scaffold;
pub mod sources;
pub mod test_runner;
mod test_support;
pub mod tree;
pub mod vendor;
pub mod workspace;

#[cfg(any(kani, feature = "kani-check"))]
mod kani_proofs;

use core::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command as ProcessCommand;

use finch_diagnostics::ColorMode;
use finchc::DriverError;

pub use cli::{
    BuildArgs, CheckArgs, CleanArgs, CliError, Command, DoctestArgs, FetchArgs, FmtArgs, InitArgs,
    LintArgs, LspArgs, NewArgs, RunArgs, TestArgs, TreeArgs, parse_args, render_help,
};
pub use fmt_cmd::{FmtCmdError, FmtOptions, FmtOutcome, run_fmt};
pub use linker::{
    BuildConfig, BuildError, BuildReport, BuiltBinary, BuiltLibrary, CheckReport, PackageMetaFile,
    ResolvedRustBinding, TargetFilter, build_single_binary, build_workspace_packages,
    check_workspace_packages,
};
use linker::{assemble_binary_package_input, assemble_library_package_input};
pub use lint_cmd::{LintCmdError, LintOptions, LintOutcome, print_lint_outcome, run_lint};
pub use manifest::{
    MANIFEST_FILE_NAME, ManifestError, RawManifest, find_enclosing_workspace,
    find_nearest_manifest, is_valid_package_name, locate_manifest, parse_manifest, read_manifest,
};
pub use scaffold::{
    ScaffoldError, ScaffoldOutcome, TemplateKind, create_new_package, init_existing_package,
};
pub use sources::{ProjectSources, SourceAccess, SourceError};
use test_runner::coverage::CoverageOptions;
pub use test_runner::{TestRunOptions, run_workspace_tests};
pub use tree::render_workspace_tree;
pub use workspace::{
    BinTarget, CACHE_DIR_NAME, IntegrationTestTarget, LibTarget, PackageInfo, PackageTargets,
    ResolvedDepEdge, Workspace, WorkspaceError, discover_package_targets,
};

/// Returns the version banner printed by `finch --version`.
pub fn version_string() -> &'static str {
    static BANNER: std::sync::LazyLock<String> =
        std::sync::LazyLock::new(|| format!("finch {}", finch_abi::TOOLCHAIN_VERSION));
    &BANNER
}

/// Top-level execution error for `finch` CLI commands.
#[derive(Debug)]
pub enum AppError {
    Cli(CliError),
    Scaffold(ScaffoldError),
    Workspace(WorkspaceError),
    Build(BuildError),
    Driver(DriverError),
    Fmt(FmtCmdError),
    Lint(LintCmdError),
    LspNotFound { searched: Vec<PathBuf> },
}

finchc::wrap_errors!(AppError {
    Cli(CliError),
    Scaffold(ScaffoldError),
    Workspace(WorkspaceError),
    Build(BuildError),
    Driver(DriverError),
    Fmt(FmtCmdError),
    Lint(LintCmdError),
});

impl AppError {
    /// Renders this error into plain or ANSI text suitable for stderr.
    pub fn render(&self, color: ColorMode) -> String {
        match self {
            Self::Cli(err) => format!("error: {err}\n"),
            Self::Scaffold(err) => format!("error: {err}\n"),
            Self::Workspace(err) => format!("error: {err}\n"),
            Self::Build(err) => err.render(color),
            Self::Driver(err) => err.render(color),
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
        }
    }
}

impl fmt::Display for AppError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.render(ColorMode::Plain))
    }
}

impl std::error::Error for AppError {}

/// The manifest that `path` names: a `finch.toml`, or a directory with one.
fn manifest_of(path: &Path) -> Option<PathBuf> {
    let manifest = if path.is_dir() {
        path.join(MANIFEST_FILE_NAME)
    } else {
        path.to_path_buf()
    };
    let named = manifest.file_name().and_then(|name| name.to_str()) == Some(MANIFEST_FILE_NAME);
    (named && manifest.is_file()).then_some(manifest)
}

/// Interpret the binary of a package, or its tests, with the dependencies
/// that `finch build` and `finch test` resolve: paths, the workspace's and
/// those from a repository.
fn interpret_package(
    cwd: &Path,
    manifest: &Path,
    args: &finchc::interpret::InterpretArgs,
    color: ColorMode,
) -> Result<i32, AppError> {
    let folder = manifest.parent().unwrap_or_else(|| Path::new("."));
    let mut ws = Workspace::discover(folder, Some(manifest), None, online(false))?;
    let graph = finchc::interpret::product(args).graph();
    if args.test {
        let selected = ws.select_packages(None, false)?;
        ws = ws.with_dev_dependencies(&selected)?;
    }
    let mut rust_cache = std::collections::BTreeMap::new();
    let (input, _) = match ws.resolve_run_target(None, None) {
        Ok((pkg, bin)) => assemble_binary_package_input(&ws, pkg, bin, &mut rust_cache, graph)?,
        // A library has tests to run, and without `--test` the check for
        // `main` says what is missing.
        Err(WorkspaceError::NoBinaryTarget { package }) if ws.packages.contains_key(&package) => {
            let pkg = ws.package(&package)?;
            assemble_library_package_input(&ws, pkg, &mut rust_cache, graph)?
        }
        // The tests of a library need no choice between the binaries.
        Err(WorkspaceError::AmbiguousBinary { available }) => {
            let current = ws.current_package.as_deref();
            match current.map(|name| ws.package(name)).transpose()? {
                Some(pkg) if args.test && pkg.targets.lib.is_some() => {
                    assemble_library_package_input(&ws, pkg, &mut rust_cache, graph)?
                }
                current => return Err(interpret_one_of(&ws, current, available, cwd).into()),
            }
        }
        Err(error) => return Err(error.into()),
    };
    let name = input.package_name.clone();
    Ok(finchc::interpret::execute_loaded(
        &input, ws.target, name, args, color,
    )?)
}

/// `finch run` asks for `-p` or `--bin` here. `finch interpret` takes a
/// path: the file of one binary of `current`, or one package of the workspace.
fn interpret_one_of(
    ws: &Workspace,
    current: Option<&PackageInfo>,
    available: Vec<String>,
    cwd: &Path,
) -> WorkspaceError {
    // The members that the search counted, so that the path can be interpreted.
    let runnable = |pkg: &&PackageInfo| pkg.default_bin().is_some();
    let example = match current {
        Some(pkg) => pkg.targets.bins.first().map(|bin| bin.path.as_path()),
        None => {
            let mut members = ws.members.iter().filter_map(|name| ws.packages.get(name));
            members.find(runnable).map(|pkg| pkg.manifest_dir.as_path())
        }
    };
    let Some(example) = example else {
        return WorkspaceError::AmbiguousBinary { available };
    };
    WorkspaceError::AmbiguousInterpretTarget {
        available,
        example: example.strip_prefix(cwd).unwrap_or(example).to_path_buf(),
        whole_package: current.is_none(),
    }
}

fn online(offline: bool) -> SourceAccess {
    if offline {
        SourceAccess::Offline
    } else {
        SourceAccess::Download
    }
}

/// Downloads what the manifests of a project name, for all its packages and
/// their tests, and writes the lock files.
fn fetch_project(cwd: &Path, manifest_path: Option<&Path>) -> Result<(), AppError> {
    let ws = Workspace::discover(cwd, manifest_path, None, SourceAccess::Update)?;
    let members = ws.members.clone();
    let ws = ws.with_dev_dependencies(&members)?;
    // This one can fail, so it goes first.
    let changed_rust = linker::lock_rust_crates(&ws)?;
    let changed = ws
        .sources
        .write_lock()
        .map_err(DriverError::io("write `finch.lock` in", &ws.root_dir))?;
    for name in ws.sources.unused() {
        eprintln!("warning: no package uses `[sources.{name}]`");
    }
    for sentence in ws.sources.other_commits() {
        eprintln!("note: {sentence}");
    }
    for (name, changed) in [("finch.lock", changed), ("finch-rust.lock", changed_rust)] {
        match (changed, ws.root_dir.join(name).exists()) {
            (true, true) => eprintln!("       Wrote {name}. Commit it with finch.toml"),
            (true, false) => eprintln!("     Removed {name}, which has nothing to lock"),
            (false, true) => eprintln!("   Unchanged {name}"),
            (false, false) => {}
        }
    }
    Ok(())
}

/// Executes a parsed [`Command`] from `cwd`, returning the process exit code.
pub fn execute_command(cmd: Command, cwd: &Path, color: ColorMode) -> Result<i32, AppError> {
    match cmd {
        Command::Version { verbose } => {
            println!("{}", version_string());
            if verbose {
                println!("runtime sources: {}", finchc::RUNTIME_SOURCES);
            }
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
            eprintln!(
                "     Created {} `{}` package at {}",
                args.kind.label(),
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
            eprintln!(
                "     Created {} `{}` package in {}",
                args.kind.label(),
                outcome.package_name,
                outcome.root_dir.display()
            );
            Ok(0)
        }
        Command::Check(args) => {
            let ws = Workspace::discover(
                cwd,
                args.manifest_path.as_deref(),
                args.target.as_deref(),
                online(args.offline),
            )?;
            let selected = ws.select_packages(args.package.as_deref(), args.workspace)?;
            let cfg = BuildConfig {
                release: args.release,
                verbose: args.verbose,
                color,
                runtime_lib: None,
            };
            let _ = check_workspace_packages(&ws, &selected, &cfg)?;
            eprintln!("    Finished `{}` profile check", cfg.profile_dir_name());
            Ok(0)
        }
        Command::Build(args) => {
            let ws = Workspace::discover(
                cwd,
                args.manifest_path.as_deref(),
                args.target.as_deref(),
                online(args.offline),
            )?;
            if args.verbose {
                for sentence in ws.sources.other_commits() {
                    eprintln!("        Note {sentence}");
                }
            }
            let selected = ws.select_packages(args.package.as_deref(), args.workspace)?;
            let cfg = BuildConfig {
                release: args.release,
                verbose: args.verbose,
                color,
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
            let ws = Workspace::discover(
                cwd,
                args.manifest_path.as_deref(),
                args.target.as_deref(),
                online(args.offline),
            )?;
            let (pkg, bin) = ws.resolve_run_target(args.package.as_deref(), args.bin.as_deref())?;
            let cfg = BuildConfig {
                release: args.release,
                verbose: args.verbose,
                color,
                runtime_lib: args.runtime_lib,
            };
            let built = build_single_binary(&ws, pkg, bin, &cfg)?;
            eprintln!("     Running `{}`", built.binary_path.display());

            let status = ProcessCommand::new(&built.binary_path)
                .args(&args.app_args)
                .status()
                .map_err(DriverError::io(
                    "execute compiled binary",
                    &built.binary_path,
                ))?;
            Ok(status.code().unwrap_or(1))
        }
        Command::Test(args) => {
            let ws = Workspace::discover(
                cwd,
                args.manifest_path.as_deref(),
                args.target.as_deref(),
                online(args.offline),
            )?;
            let selected = ws.select_packages(args.package.as_deref(), args.workspace)?;
            let cfg = BuildConfig {
                release: args.release,
                verbose: args.verbose,
                color,
                runtime_lib: args.runtime_lib,
            };
            let coverage = args.coverage.then(|| CoverageOptions {
                cwd: cwd.to_path_buf(),
                changed: args.changed,
                deny_untested: args.deny_untested,
                lcov: args.lcov,
                shares: args.verbose,
            });
            let opts = TestRunOptions {
                coverage,
                run: args.run,
                lib_only: args.lib,
                specific_integration_test: args.test,
                name_filters: args.filters,
            };
            let ws = ws.with_dev_dependencies(&selected)?;
            let passed = run_workspace_tests(&ws, &selected, &opts, &cfg)?;
            Ok(i32::from(!passed))
        }
        Command::Fuzz(args) => {
            let config = BuildConfig {
                release: true,
                verbose: args.verbose,
                color,
                runtime_lib: args.runtime_lib.clone(),
            };
            let passed = test_runner::fuzz::run(&args, cwd, &config)?;
            Ok(i32::from(!passed))
        }
        Command::Mutate(args) => {
            let config = BuildConfig {
                release: args.release,
                verbose: args.verbose,
                color,
                runtime_lib: args.runtime_lib.clone(),
            };
            let passed = test_runner::mutate::run(&args, cwd, &config)?;
            Ok(i32::from(!passed))
        }
        Command::Interpret(mut args) => {
            let path = cwd.join(
                args.path
                    .take()
                    .unwrap_or_else(|| MANIFEST_FILE_NAME.into()),
            );
            match manifest_of(&path) {
                Some(manifest) => interpret_package(cwd, &manifest, &args, color),
                // A single file, or a directory of sources without a manifest.
                None => {
                    args.path = Some(path);
                    Ok(finchc::interpret::execute(&args, color)?)
                }
            }
        }
        Command::Doctest(mut args) => {
            args.options.path = args.options.path.map(|path| cwd.join(path));
            Ok(i32::from(args.execute(color)?))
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
        Command::Lint(args) if args.list => {
            print!("{}", finch_lint::format_catalog());
            Ok(0)
        }
        Command::Lint(args) => {
            let opts = LintOptions {
                extended: args.extended,
                fix: args.fix,
                dry_run: args.dry_run,
                deny_warnings: args.deny_warnings,
                allow: args.allow,
                package: args.package,
                workspace: args.workspace,
                manifest_path: args.manifest_path,
                target: args.target,
                target_path: args.target_path,
                offline: args.offline,
            };
            let outcome = run_lint(cwd, &opts, color)?;
            print_lint_outcome(&outcome);
            if args.deny_warnings && outcome.warning_count > 0 {
                Ok(1)
            } else {
                Ok(0)
            }
        }
        Command::Fetch(args) => {
            fetch_project(cwd, args.manifest_path.as_deref())?;
            Ok(0)
        }
        Command::Add(args) => {
            let fetch = || fetch_project(cwd, args.manifest_path.as_deref());
            edit::add(cwd, &args, fetch)?;
            Ok(0)
        }
        Command::Update(args) => {
            let fetch = || fetch_project(cwd, args.manifest_path.as_deref());
            edit::update(cwd, &args, fetch)?;
            Ok(0)
        }
        Command::Vendor(args) => {
            let fetch = || fetch_project(cwd, args.manifest_path.as_deref());
            vendor::vendor(cwd, &args, fetch)?;
            Ok(0)
        }
        Command::Publish(args) => {
            publish::publish(cwd, &args)?;
            Ok(0)
        }
        Command::Metadata(args) => {
            let ws = Workspace::discover(
                cwd,
                args.manifest_path.as_deref(),
                None,
                SourceAccess::Offline,
            )?;
            let members = ws.members.clone();
            let ws = ws.with_dev_dependencies(&members)?;
            metadata::write(&ws, args.release, std::io::stdout().lock()).map_err(
                DriverError::io("write workspace metadata for", &ws.root_dir),
            )?;
            Ok(0)
        }
        Command::Tree(args) => {
            let ws = Workspace::discover(
                cwd,
                args.manifest_path.as_deref(),
                None,
                online(args.offline),
            )?;
            let selected = ws.select_packages(args.package.as_deref(), false)?;
            let ws = ws.with_dev_dependencies(&selected)?;
            let rendered = render_workspace_tree(&ws, args.package.as_deref())?;
            print!("{rendered}");
            Ok(0)
        }
        Command::Clean(args) => {
            let ws = Workspace::discover(
                cwd,
                args.manifest_path.as_deref(),
                None,
                SourceAccess::Ignore,
            )?;
            let mut removed_any = false;
            for dir in [&ws.target_dir, &ws.cache_dir] {
                if dir.exists() {
                    fs::remove_dir_all(dir)
                        .map_err(DriverError::io("remove build artifact directory", dir))?;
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
    let beside_finch = std::env::current_exe()
        .ok()
        .and_then(|exe| Some(exe.parent()?.to_path_buf()));
    let cargo_bin = std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".cargo/bin"));
    let on_path = std::env::var_os("PATH")
        .map(|path| std::env::split_paths(&path).collect::<Vec<_>>())
        .unwrap_or_default();

    let named: Vec<PathBuf> = beside_finch
        .into_iter()
        .chain(cargo_bin)
        .map(|dir| dir.join("finch-lsp"))
        .collect();
    let on_path = on_path.into_iter().map(|dir| dir.join("finch-lsp"));
    let Some(lsp_bin) = named
        .iter()
        .cloned()
        .chain(on_path)
        .find(|path| path.is_file())
    else {
        return Err(AppError::LspNotFound { searched: named });
    };

    let status = ProcessCommand::new(&lsp_bin)
        .args(forward_args)
        .status()
        .map_err(DriverError::io("launch `finch-lsp`", &lsp_bin))?;
    Ok(status.code().unwrap_or(1))
}
