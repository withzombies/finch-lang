//! `finch lint [--manifest-path <path>] [--deny-warnings | -D warnings] [--allow <code_or_name>] [target_path]`
//! driver delegating static analysis to `finch-lint`.

use core::fmt;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use finch_diagnostics::{ColorMode, DiagnosticBag, DiagnosticEmitter, SourceMap};
use finch_lint::{LintConfig, format_summary};
use finch_sema::{ImportGraph, PackageInput};
use finchc::driver::{
    apply_lint_allow_args, apply_or_preview_lint_fixes, check_and_lint_retaining_asts,
};

use crate::linker::{
    BuildError, ResolvedRustBinding, assemble_binary_package_input, assemble_library_package_input,
};
use crate::manifest::MANIFEST_FILE_NAME;
use crate::workspace::{Workspace, WorkspaceError};

/// Options for `finch lint`.
#[derive(Debug, Clone, Default)]
pub struct LintOptions {
    pub extended: bool,
    pub fix: bool,
    pub dry_run: bool,
    pub deny_warnings: bool,
    pub allow: Vec<String>,
    pub package: Option<String>,
    pub workspace: bool,
    pub manifest_path: Option<PathBuf>,
    pub target: Option<String>,
    pub target_path: Option<PathBuf>,
    pub offline: bool,
}

fn merge_module_warnings(
    source_map: &SourceMap,
    sema_bag: &DiagnosticBag,
    mut lint_bag: DiagnosticBag,
    pending: &BTreeSet<String>,
) -> DiagnosticBag {
    for diagnostic in sema_bag.diagnostics() {
        if diagnostic
            .primary_span()
            .and_then(|span| source_map.get(span.file))
            .is_some_and(|file| pending.contains(file.name()))
        {
            lint_bag.emit(diagnostic.clone());
        }
    }
    lint_bag.sort_deterministic();
    lint_bag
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
    PathNotFound { path: PathBuf },
    Diagnostics { rendered: String },
}

finchc::wrap_errors!(LintCmdError {
    Workspace(WorkspaceError),
    Build(BuildError),
});

impl LintCmdError {
    /// Renders this error into plain or ANSI text suitable for stderr.
    pub fn render(&self, color: ColorMode) -> String {
        match self {
            Self::Workspace(err) => format!("error: {err}\n"),
            Self::Build(err) => err.render(color),
            Self::UnknownRule(rule) => finchc::driver::unknown_lint_rule(rule),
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
    let mut config = LintConfig::new()
        .with_extended(options.extended)
        .with_deny_warnings(options.deny_warnings);
    apply_lint_allow_args(&mut config, &options.allow).map_err(LintCmdError::UnknownRule)?;

    if let Some(raw_target) = &options.target_path {
        let resolved = if raw_target.is_absolute() {
            raw_target.clone()
        } else {
            cwd.join(raw_target)
        };
        if !resolved.exists() {
            return Err(LintCmdError::PathNotFound { path: resolved });
        }
        let manifest = resolved.join(MANIFEST_FILE_NAME);
        if manifest.is_file() {
            return lint_workspace(cwd, Some(&manifest), options, &mut config, color);
        }
        // Without a manifest the path is a project as `finchc` reads one: a
        // file, or a directory with its sources in `src` when it has one.
        let project = finchc::project::load_project_for(
            Some(&resolved),
            options.target.as_deref(),
            ImportGraph::Tests,
        )
        .map_err(|err| BuildError::Driver(err.into()))?;
        config.target = project.target;
        let input = project.package_input;
        let files = input
            .modules
            .iter()
            .flat_map(|m| m.files.iter().map(|(name, _)| name.clone()))
            .collect();
        return lint_targets(vec![(input, files)], options, &config, color);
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
    let ws = Workspace::discover(
        cwd,
        manifest_path,
        options.target.as_deref(),
        crate::online(options.offline),
    )?;
    config.target = ws.target;
    let selected = ws.select_packages(options.package.as_deref(), options.workspace)?;
    let ws = ws.with_dev_dependencies(&selected)?;

    let mut rust_cache: BTreeMap<String, ResolvedRustBinding> = BTreeMap::new();
    let mut targets = Vec::new();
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
            targets.push((pkg_input, pkg_files.clone()));
        }
        for bin in &pkg.targets.bins {
            let (pkg_input, _rust_list) =
                assemble_binary_package_input(&ws, pkg, bin, &mut rust_cache, ImportGraph::Tests)?;
            targets.push((pkg_input, pkg_files.clone()));
        }
    }
    lint_targets(targets, options, config, color)
}

/// Collect the selected inputs before making edits. A broken later binary
/// must not leave earlier library sources partially fixed.
fn lint_targets(
    mut targets: Vec<(PackageInput, BTreeSet<String>)>,
    options: &LintOptions,
    config: &LintConfig,
    color: ColorMode,
) -> Result<LintOutcome, LintCmdError> {
    let mut rendered =
        apply_or_preview_lint_fixes(&mut targets, options.fix, options.dry_run, config).map_err(
            |message| LintCmdError::Diagnostics {
                rendered: format!("error: {message}"),
            },
        )?;
    let mut linted_files = BTreeSet::new();
    let mut warning_count = 0usize;
    for (input, selected) in targets {
        let pending: BTreeSet<String> = selected.difference(&linted_files).cloned().collect();
        let (source_map, sema_bag, lint_bag) = check_and_lint_retaining_asts(
            &input,
            config.target,
            ImportGraph::Tests,
            config,
            &pending,
        )
        .map_err(BuildError::Driver)?;
        let bag = merge_module_warnings(&source_map, &sema_bag, lint_bag, &pending);
        for sf in source_map.files() {
            if pending.contains(sf.name()) {
                linted_files.insert(sf.name().to_string());
            }
        }
        if !bag.is_empty() {
            warning_count += bag.warning_count();
            if !rendered.is_empty() {
                rendered.push('\n');
            }
            rendered.push_str(&DiagnosticEmitter::new(&source_map, color).render_bag(&bag));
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

    /// A directory without a manifest is the project that `finchc` reads: its
    /// sources are in `src`, and a dash in its name is no part of the name of
    /// the package. `notes.finch` beside `src` is not a source of it.
    #[test]
    #[cfg_attr(miri, ignore = "reads and writes files")]
    fn a_directory_without_a_manifest_is_linted_from_src_under_a_valid_name() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("bird-notes");
        fs::create_dir_all(project.join("src")).unwrap();
        fs::write(
            project.join("src/main.finch"),
            "func main() {\n    var count = 3\n    print(count)\n}\n",
        )
        .unwrap();
        fs::write(project.join("notes.finch"), "this is no Finch source\n").unwrap();

        let options = super::LintOptions {
            target_path: Some("bird-notes".into()),
            ..Default::default()
        };
        let outcome = super::run_lint(dir.path(), &options, ColorMode::Plain).unwrap();
        assert_eq!(outcome.files_linted, 1);
        assert_eq!(outcome.warning_count, 1);
        assert!(outcome.rendered.contains("L0001"), "{}", outcome.rendered);
        assert!(
            outcome.rendered.contains("bird-notes/src/main.finch:2:"),
            "{}",
            outcome.rendered
        );

        // The package is `bird_notes`, as under `finchc`.
        let loaded =
            finchc::project::load_project_for(Some(&project), None, finch_sema::ImportGraph::Tests)
                .unwrap();
        assert_eq!(loaded.package_input.package_name, "bird_notes");
    }
}
