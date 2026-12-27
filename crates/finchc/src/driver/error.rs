//! The error of every compiler command, and how it is printed.

use core::fmt;
use std::path::{Path, PathBuf};

use finch_bindgen::BindgenError;
use finch_codegen::{CodegenError, LinkError};
use finch_diagnostics::{ColorMode, DiagnosticBag, DiagnosticEmitter, SourceMap};

use super::lint::unknown_lint_rule;
use crate::backend::LoweringError;
use crate::cli::CliError;
use crate::project::ProjectError;
use crate::runtime_locator::RuntimeLocateError;
use crate::scaffold::ScaffoldError;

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
    Bindgen(finch_project::Error),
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
