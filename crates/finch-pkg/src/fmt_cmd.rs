//! `finch fmt [--check] [-p <pkg>] [--workspace] [paths...]` driver delegating
//! formatting and diff generation to `finch-fmt`.

use core::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use finch_diagnostics::{ColorMode, DiagnosticEmitter};
use finch_fmt::{FormatConfig, FormatError, format_file};

use crate::workspace::{Workspace, WorkspaceError, include_source_dir};

/// Options for `finch fmt`.
#[derive(Debug, Clone, Default)]
pub struct FmtOptions {
    pub check: bool,
    pub package: Option<String>,
    pub workspace: bool,
    pub manifest_path: Option<PathBuf>,
    pub paths: Vec<PathBuf>,
    pub verbose: bool,
}

/// Summary of a `finch fmt` run.
#[derive(Debug, Clone, Default)]
pub struct FmtOutcome {
    pub files_checked: usize,
    pub files_changed: usize,
    pub diffs: Vec<(PathBuf, String)>,
}

/// Errors produced by `finch fmt`.
#[derive(Debug)]
pub enum FmtCmdError {
    Workspace(WorkspaceError),
    PathNotFound {
        path: PathBuf,
    },
    FormatErrors {
        rendered: Vec<String>,
    },
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
}

impl From<WorkspaceError> for FmtCmdError {
    fn from(err: WorkspaceError) -> Self {
        Self::Workspace(err)
    }
}

impl fmt::Display for FmtCmdError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Workspace(err) => write!(f, "{err}"),
            Self::PathNotFound { path } => {
                write!(f, "path `{}` does not exist", path.display())
            }
            Self::FormatErrors { rendered } => {
                for msg in rendered {
                    f.write_str(msg)?;
                    if !msg.ends_with('\n') {
                        writeln!(f)?;
                    }
                }
                Ok(())
            }
            Self::Io { path, source } => {
                write!(f, "I/O error at `{}`: {source}", path.display())
            }
        }
    }
}

impl std::error::Error for FmtCmdError {}

/// Executes `finch fmt` on explicit paths or discovered workspace/package `.finch` files.
pub fn run_fmt(
    cwd: &Path,
    options: &FmtOptions,
    color: ColorMode,
) -> Result<FmtOutcome, FmtCmdError> {
    let files = collect_target_files(cwd, options)?;
    let config = FormatConfig::default();

    let mut outcome = FmtOutcome::default();
    let mut errors = Vec::new();

    for path in files {
        outcome.files_checked += 1;
        match format_file(&path, options.check, &config) {
            Ok(res) => {
                if res.changed {
                    outcome.files_changed += 1;
                    if options.check {
                        let diff = res.unified_diff.unwrap_or_else(|| {
                            format!("file `{}` is not formatted\n", path.display())
                        });
                        println!("Diff in {}:", path.display());
                        print!("{diff}");
                        if !diff.ends_with('\n') {
                            println!();
                        }
                        outcome.diffs.push((path, diff));
                    } else if options.verbose {
                        eprintln!("Formatted {}", path.display());
                    }
                }
            }
            Err(err) => {
                errors.push(render_format_error(&err, color));
            }
        }
    }

    if !errors.is_empty() {
        return Err(FmtCmdError::FormatErrors { rendered: errors });
    }

    Ok(outcome)
}

fn collect_target_files(cwd: &Path, options: &FmtOptions) -> Result<Vec<PathBuf>, FmtCmdError> {
    let mut files = Vec::new();
    if !options.paths.is_empty() {
        for raw in &options.paths {
            let path = if raw.is_absolute() {
                raw.clone()
            } else {
                cwd.join(raw)
            };
            if !path.exists() {
                return Err(FmtCmdError::PathNotFound { path });
            }
            if path.is_file() {
                files.push(path);
            } else if path.is_dir() {
                collect_finch_recursive(&path, &mut files)?;
            }
        }
    } else {
        let ws = Workspace::discover(cwd, options.manifest_path.as_deref(), None)?;
        let selected = ws.select_packages(options.package.as_deref(), options.workspace)?;
        for pkg_name in selected {
            let pkg = ws.package(&pkg_name)?;
            files.extend(pkg.all_finch_files()?);
        }
    }

    files.sort();
    files.dedup();
    Ok(files)
}

fn collect_finch_recursive(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), FmtCmdError> {
    let rd = fs::read_dir(dir).map_err(|source| FmtCmdError::Io {
        path: dir.to_path_buf(),
        source,
    })?;
    let mut entries = Vec::new();
    for item in rd {
        entries.push(item.map_err(|source| FmtCmdError::Io {
            path: dir.to_path_buf(),
            source,
        })?);
    }
    entries.sort_by_key(|e| e.file_name());

    for entry in entries {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if path.is_dir() {
            if !include_source_dir(name.as_bytes(), false) {
                continue;
            }
            collect_finch_recursive(&path, out)?;
        } else if path.extension().and_then(|s| s.to_str()) == Some("finch") {
            out.push(path);
        }
    }
    Ok(())
}

fn render_format_error(err: &FormatError, color: ColorMode) -> String {
    match err {
        FormatError::Syntax {
            source_map,
            diagnostics,
        } => DiagnosticEmitter::new(source_map, color).render_bag(diagnostics),
        FormatError::Io { path, source } => {
            format!(
                "error: failed to read/write `{}`: {source}\n",
                path.display()
            )
        }
        FormatError::TokenMismatch { file_name, detail } => {
            format!("error: formatter token mismatch in `{file_name}`: {detail}\n")
        }
    }
}
