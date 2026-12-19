//! `finch lint [--manifest-path <path>] [--deny-warnings | -D warnings] [--allow <code_or_name>] [target_path]`
//! driver delegating static analysis to `finch-lint`.

use core::fmt;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use finch_diagnostics::{ColorMode, DiagnosticEmitter};
use finch_lint::{
    LintConfig, format_summary, lint_checked_package, lint_package, lint_standalone_file,
};
use finch_sema::{ImportGraph, load_directory_input};

use crate::linker::{
    BuildError, ResolvedRustBinding, assemble_binary_package_input, assemble_library_package_input,
    run_sema_checked,
};
use crate::manifest::MANIFEST_FILE_NAME;
use crate::workspace::{Workspace, WorkspaceError};

/// Options for `finch lint`.
#[derive(Debug, Clone, Default)]
pub struct LintOptions {
    pub deny_warnings: bool,
    pub allow: Vec<String>,
    pub package: Option<String>,
    pub workspace: bool,
    pub manifest_path: Option<PathBuf>,
    pub target: Option<String>,
    pub target_path: Option<PathBuf>,
}

fn module_warnings(
    sema: &finch_sema::SemaOutput,
    config: &LintConfig,
    pending: &BTreeSet<String>,
) -> finch_diagnostics::DiagnosticBag {
    let mut bag = lint_checked_package(&sema.package, &sema.source_map, config, Some(pending));
    for diagnostic in sema.diagnostics.diagnostics() {
        if diagnostic
            .primary_span()
            .and_then(|span| sema.source_map.get(span.file))
            .is_some_and(|file| pending.contains(file.name()))
        {
            bag.emit(diagnostic.clone());
        }
    }
    bag.sort_deterministic();
    bag
}

/// Summary of a `finch lint` run.
#[derive(Debug, Clone, Default)]
pub struct LintOutcome {
    pub files_linted: usize,
    pub warning_count: usize,
    pub rendered: String,
}

/// Errors produced by `finch lint`.
#[derive(Debug)]
pub enum LintCmdError {
    Workspace(WorkspaceError),
    Build(BuildError),
    UnknownRule(String),
    PathNotFound {
        path: PathBuf,
    },
    Diagnostics {
        rendered: String,
    },
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
}

impl From<WorkspaceError> for LintCmdError {
    fn from(err: WorkspaceError) -> Self {
        Self::Workspace(err)
    }
}

impl From<BuildError> for LintCmdError {
    fn from(err: BuildError) -> Self {
        Self::Build(err)
    }
}

impl LintCmdError {
    /// Renders this error into plain or ANSI text suitable for stderr.
    pub fn render(&self, color: ColorMode) -> String {
        match self {
            Self::Workspace(err) => format!("error: {err}\n"),
            Self::Build(err) => err.render(color),
            Self::UnknownRule(rule) => {
                format!("error: unknown lint rule `{rule}` passed to `--allow`\n")
            }
            Self::PathNotFound { path } => {
                format!("error: path `{}` does not exist\n", path.display())
            }
            Self::Diagnostics { rendered } => {
                if rendered.ends_with('\n') {
                    rendered.clone()
                } else {
                    format!("{rendered}\n")
                }
            }
            Self::Io { path, source } => {
                format!("error: I/O error at `{}`: {source}\n", path.display())
            }
        }
    }
}

impl fmt::Display for LintCmdError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.render(ColorMode::Plain))
    }
}

impl std::error::Error for LintCmdError {}

/// Executes `finch lint` on an explicit file/directory or the discovered workspace/package.
pub fn run_lint(
    cwd: &Path,
    options: &LintOptions,
    color: ColorMode,
) -> Result<LintOutcome, LintCmdError> {
    let mut config = LintConfig::new().with_deny_warnings(options.deny_warnings);
    for raw in &options.allow {
        for token in raw.split(',') {
            let trimmed = token.trim();
            if trimmed.is_empty() {
                continue;
            }
            if !config.allow_by_name(trimmed) {
                return Err(LintCmdError::UnknownRule(trimmed.to_string()));
            }
        }
    }

    if let Some(raw_target) = &options.target_path {
        let resolved = if raw_target.is_absolute() {
            raw_target.clone()
        } else {
            cwd.join(raw_target)
        };
        if !resolved.exists() {
            return Err(LintCmdError::PathNotFound { path: resolved });
        }
        if resolved.is_file() {
            let report =
                lint_standalone_file(&resolved, &config).map_err(|source| LintCmdError::Io {
                    path: resolved.clone(),
                    source,
                })?;
            if report.has_errors() {
                return Err(LintCmdError::Diagnostics {
                    rendered: report.render(color),
                });
            }
            return Ok(LintOutcome {
                files_linted: report.files_linted,
                warning_count: report.warning_count,
                rendered: report.render(color),
            });
        }
        if resolved.is_dir() {
            let manifest = resolved.join(MANIFEST_FILE_NAME);
            if manifest.is_file() {
                return lint_workspace(cwd, Some(&manifest), options, &mut config, color);
            }
            let pkg_name = resolved
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("main");
            let input =
                load_directory_input(&resolved, pkg_name).map_err(|source| LintCmdError::Io {
                    path: resolved.clone(),
                    source,
                })?;
            let report = lint_package(&input, &config);
            if report.has_errors() {
                return Err(LintCmdError::Diagnostics {
                    rendered: report.render(color),
                });
            }
            return Ok(LintOutcome {
                files_linted: report.files_linted,
                warning_count: report.warning_count,
                rendered: report.render(color),
            });
        }
    }

    lint_workspace(
        cwd,
        options.manifest_path.as_deref(),
        options,
        &mut config,
        color,
    )
}

fn lint_workspace(
    cwd: &Path,
    manifest_path: Option<&Path>,
    options: &LintOptions,
    config: &mut LintConfig,
    color: ColorMode,
) -> Result<LintOutcome, LintCmdError> {
    let ws = Workspace::discover(cwd, manifest_path, options.target.as_deref())?;
    config.target = ws.target;
    let selected = ws.select_packages(options.package.as_deref(), options.workspace)?;
    let ws = ws.with_dev_dependencies(&selected)?;

    let mut rust_cache: BTreeMap<String, ResolvedRustBinding> = BTreeMap::new();
    let mut linted_files: BTreeSet<String> = BTreeSet::new();
    let mut warning_count = 0usize;
    let mut rendered = String::new();

    for pkg_name in &selected {
        let pkg = ws.package(pkg_name)?;
        let pkg_files: BTreeSet<String> = pkg
            .all_finch_files()?
            .into_iter()
            .map(|p| p.display().to_string())
            .collect();

        if pkg.targets.lib.is_some() {
            let (pkg_input, _rust_list) =
                assemble_library_package_input(&ws, pkg, &mut rust_cache, ImportGraph::Tests)?;
            let sema = run_sema_checked(&pkg_input, ws.target, ImportGraph::Tests)?;
            let pending: BTreeSet<String> = pkg_files
                .iter()
                .filter(|f| !linted_files.contains(*f))
                .cloned()
                .collect();
            let bag = module_warnings(&sema, config, &pending);
            for sf in sema.source_map.files() {
                if pending.contains(sf.name()) {
                    linted_files.insert(sf.name().to_string());
                }
            }
            if !bag.is_empty() {
                warning_count = warning_count.saturating_add(bag.warning_count());
                let chunk = DiagnosticEmitter::new(&sema.source_map, color).render_bag(&bag);
                if !rendered.is_empty() && !rendered.ends_with('\n') {
                    rendered.push('\n');
                }
                if !rendered.is_empty() {
                    rendered.push('\n');
                }
                rendered.push_str(&chunk);
            }
        }

        for bin in &pkg.targets.bins {
            let (pkg_input, _rust_list) =
                assemble_binary_package_input(&ws, pkg, bin, &mut rust_cache, ImportGraph::Tests)?;
            let sema = run_sema_checked(&pkg_input, ws.target, ImportGraph::Tests)?;
            let pending: BTreeSet<String> = pkg_files
                .iter()
                .filter(|f| !linted_files.contains(*f))
                .cloned()
                .collect();
            let bag = module_warnings(&sema, config, &pending);
            for sf in sema.source_map.files() {
                if pending.contains(sf.name()) {
                    linted_files.insert(sf.name().to_string());
                }
            }
            if !bag.is_empty() {
                warning_count = warning_count.saturating_add(bag.warning_count());
                let chunk = DiagnosticEmitter::new(&sema.source_map, color).render_bag(&bag);
                if !rendered.is_empty() && !rendered.ends_with('\n') {
                    rendered.push('\n');
                }
                if !rendered.is_empty() {
                    rendered.push('\n');
                }
                rendered.push_str(&chunk);
            }
        }
    }

    Ok(LintOutcome {
        files_linted: linted_files.len(),
        warning_count,
        rendered,
    })
}

/// Prints lint diagnostics and summary line to stderr.
pub fn print_lint_outcome(outcome: &LintOutcome) {
    if !outcome.rendered.is_empty() {
        eprint!("{}", outcome.rendered);
        if !outcome.rendered.ends_with('\n') {
            eprintln!();
        }
    }
    eprintln!("{}", format_summary("finch lint", outcome.warning_count));
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use std::fs;

    use finch_diagnostics::ColorMode;

    use crate::{execute_command, parse_args};

    #[test]
    fn finch_lint_cli_single_file_and_deny_warnings() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("sample.finch");
        fs::write(&file, "func main() {\n    var x = 42\n    print(x)\n}\n").unwrap();

        let cmd = parse_args(["lint", file.to_str().unwrap()]).unwrap();
        let code = execute_command(cmd, dir.path(), ColorMode::Plain).unwrap();
        assert_eq!(code, 0, "warnings alone should exit 0 by default");

        let cmd_deny = parse_args(["lint", "--deny-warnings", file.to_str().unwrap()]).unwrap();
        let code_deny = execute_command(cmd_deny, dir.path(), ColorMode::Plain).unwrap();
        assert_eq!(code_deny, 1, "--deny-warnings should exit 1 on warnings");

        let cmd_short_deny =
            parse_args(["lint", "-D", "warnings", file.to_str().unwrap()]).unwrap();
        let code_short = execute_command(cmd_short_deny, dir.path(), ColorMode::Plain).unwrap();
        assert_eq!(code_short, 1, "-D warnings should exit 1 on warnings");

        let cmd_allow = parse_args([
            "lint",
            "--deny-warnings",
            "--allow",
            "L0001",
            file.to_str().unwrap(),
        ])
        .unwrap();
        let code_allow = execute_command(cmd_allow, dir.path(), ColorMode::Plain).unwrap();
        assert_eq!(code_allow, 0, "--allow L0001 should silence the warning");
    }

    #[test]
    fn finch_lint_cli_package_manifest_and_compile_error() {
        let dir = tempfile::tempdir().unwrap();
        let pkg = dir.path().join("demo");
        fs::create_dir_all(pkg.join("src")).unwrap();
        fs::write(
            pkg.join("finch.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        fs::write(
            pkg.join("src/main.finch"),
            "func main() {\n    let x = 1\n    print(x)\n}\n",
        )
        .unwrap();

        let manifest = pkg.join("finch.toml");
        let cmd = parse_args([
            "lint",
            "--deny-warnings",
            "--manifest-path",
            manifest.to_str().unwrap(),
        ])
        .unwrap();
        assert_eq!(
            execute_command(cmd, dir.path(), ColorMode::Plain).unwrap(),
            0
        );

        // Compile error must fail with Err (exit 1 in main).
        fs::write(
            pkg.join("src/main.finch"),
            "func main() { let x: Int = \"oops\" }\n",
        )
        .unwrap();
        let cmd_err = parse_args(["lint", "--manifest-path", manifest.to_str().unwrap()]).unwrap();
        assert!(execute_command(cmd_err, dir.path(), ColorMode::Plain).is_err());
    }
}
