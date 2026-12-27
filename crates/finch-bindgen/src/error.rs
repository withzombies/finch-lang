//! Structured error types and diagnostic conversions for `finch-bindgen`.

use core::fmt;
use std::path::PathBuf;

use finch_abi::TargetError;
use finch_diagnostics::{Diagnostic, DiagnosticCode, codes};

/// Details of a single unsupported public Rust item encountered during binding
/// generation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnsupportedItemInfo {
    /// Canonical Rust item path (e.g. `parse`, `MyStruct`, `Regex::find_iter`).
    pub rust_path: String,
    /// Human-readable reason explaining why this item cannot be bound directly.
    pub reason: String,
    /// Actionable guidance (e.g. writing an adapter or switching to selected exports).
    pub suggestion: String,
}

/// Errors produced while parsing `finch.toml`, inspecting Rust crate public
/// surfaces, resolving export policies, mapping Finch names, or generating C-ABI
/// shims and `.meta` summaries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BindgenError {
    /// Target platform validation failed (historical design archive: `book/plan.md`).
    UnsupportedTarget(TargetError),
    /// Filesystem I/O failure.
    Io {
        /// Path that failed to be read or written.
        path: PathBuf,
        /// Underlying OS error description.
        message: String,
    },
    /// Failed to parse `finch.toml` syntax or schema.
    ManifestParse {
        /// Parser error message.
        message: String,
    },
    /// Semantic validation error in `finch.toml`.
    ManifestValidation {
        /// Optional `[rust.<pkg>]` package name associated with the error.
        package: Option<String>,
        /// Validation failure description.
        message: String,
    },
    /// Failed to parse Rust crate source files or explicit inventory manifest.
    InventoryParse {
        /// Source file or manifest path.
        path: PathBuf,
        /// Parser error message.
        message: String,
    },
    /// A selected export path does not exist in the crate's inventory.
    MissingExport {
        /// Finch package name (`[rust.<pkg>]`).
        package: String,
        /// Requested Rust path.
        rust_path: String,
    },
    /// A selected export path exists in the crate, but is not `pub`.
    PrivateExport {
        /// Finch package name (`[rust.<pkg>]`).
        package: String,
        /// Requested private Rust path.
        rust_path: String,
    },
    /// A single selected item is unsupported across the C ABI.
    UnsupportedItem {
        /// Finch package name (`[rust.<pkg>]`).
        package: String,
        /// Unsupported item details.
        item: UnsupportedItemInfo,
    },
    /// Whole-crate export (`exports = "*"`) encountered one or more unsupported
    /// public items and refuses to silently emit a partial binding.
    UnsupportedWholeCrateItems {
        /// Finch package name (`[rust.<pkg>]`).
        package: String,
        /// All unsupported public items found in deterministic order.
        items: Vec<UnsupportedItemInfo>,
    },
    /// Two or more Rust items map to the same Finch callable signature or type name.
    NamingCollision {
        /// Finch package name (`[rust.<pkg>]`).
        package: String,
        /// Colliding Finch name or callable key.
        finch_name: String,
        /// Rust item paths that collided.
        rust_paths: Vec<String>,
    },
    /// An explicit rename or label override in `finch.toml` is invalid.
    InvalidRename {
        /// Finch package name (`[rust.<pkg>]`).
        package: String,
        /// Rust item path referenced by the rename.
        rust_path: String,
        /// Requested replacement name.
        target_name: String,
        /// Explanation of why the rename is invalid.
        reason: String,
    },
    /// A configuration contract (`blocking`, `send_types`, `labels`, etc.) is invalid.
    InvalidContract {
        /// Finch package name (`[rust.<pkg>]`).
        package: String,
        /// Explanation of the contract violation.
        message: String,
    },
    /// Invoking `cargo build` to compile the generated Rust `staticlib` wrapper failed.
    WrapperBuildFailed {
        /// Finch package name (`[rust.<pkg>]`).
        package: String,
        /// Path to the generated wrapper crate's `Cargo.toml`.
        manifest_path: PathBuf,
        /// Exit status code from Cargo (if available).
        status_code: Option<i32>,
        /// Captured Cargo stdout.
        stdout: String,
        /// Captured Cargo stderr.
        stderr: String,
    },
}

impl From<TargetError> for BindgenError {
    fn from(err: TargetError) -> Self {
        Self::UnsupportedTarget(err)
    }
}

/// A failure of the manifest is the case of the same name here, so the table
/// below stays the one place for its code and wording.
impl From<finch_project::Error> for BindgenError {
    fn from(err: finch_project::Error) -> Self {
        use finch_project::Error;
        match err {
            Error::UnsupportedTarget(err) => Self::UnsupportedTarget(err),
            Error::Io { path, message } => Self::Io { path, message },
            Error::Parse { message } => Self::ManifestParse { message },
            Error::Validation { package, message } => Self::ManifestValidation { package, message },
            Error::InvalidRename {
                package,
                rust_path,
                target_name,
                reason,
            } => Self::InvalidRename {
                package,
                rust_path,
                target_name,
                reason,
            },
        }
    }
}

/// What one [`BindgenError`] says: the only table of codes and wording.
struct Parts {
    code: DiagnosticCode,
    message: String,
    notes: Vec<String>,
    help: Option<String>,
}

impl Parts {
    fn new(code: DiagnosticCode, message: String) -> Self {
        Self {
            code,
            message,
            notes: Vec::new(),
            help: None,
        }
    }

    fn help(mut self, help: impl Into<String>) -> Self {
        self.help = Some(help.into());
        self
    }
}

impl BindgenError {
    /// Converts this bindgen error into a structured compiler [`Diagnostic`].
    pub fn to_diagnostic(&self) -> Diagnostic {
        let parts = self.parts();
        let mut diag = Diagnostic::error(parts.message).with_code(parts.code);
        for note in parts.notes {
            diag = diag.with_note(note);
        }
        match parts.help {
            Some(help) => diag.with_help(help),
            None => diag,
        }
    }

    fn parts(&self) -> Parts {
        match self {
            Self::UnsupportedTarget(err) => Parts::new(codes::E0901, err.to_string()),
            Self::Io { path, message } => Parts::new(
                codes::E0902,
                format!("I/O error at `{}`: {message}", path.display()),
            ),
            Self::ManifestParse { message } => Parts::new(
                codes::E0903,
                format!("failed to parse `finch.toml`: {message}"),
            ),
            Self::ManifestValidation { package, message } => Parts::new(
                codes::E0904,
                match package {
                    Some(pkg) => format!("invalid `[rust.{pkg}]` configuration: {message}"),
                    None => format!("invalid `finch.toml` configuration: {message}"),
                },
            ),
            Self::InventoryParse { path, message } => Parts::new(
                codes::E0905,
                format!(
                    "failed to inspect Rust crate inventory at `{}`: {message}",
                    path.display()
                ),
            ),
            Self::MissingExport { package, rust_path } => Parts::new(
                codes::E0906,
                format!(
                    "selected export `{rust_path}` in `[rust.{package}]` was not found in the Rust crate"
                ),
            )
            .help(format!(
                "verify the path `{rust_path}` exists and is publicly exported by the crate"
            )),
            Self::PrivateExport { package, rust_path } => Parts::new(
                codes::E0907,
                format!(
                    "selected export `{rust_path}` in `[rust.{package}]` is private and cannot be exported"
                ),
            )
            .help("mark the item `pub` in the Rust crate or wrap it in a companion adapter crate"),
            Self::UnsupportedItem { package, item } => Parts::new(
                codes::E0908,
                format!(
                    "unsupported Rust export `{}` in `[rust.{package}]`: {}",
                    item.rust_path, item.reason
                ),
            )
            .help(item.suggestion.clone()),
            Self::UnsupportedWholeCrateItems { package, items } => {
                let mut parts = Parts::new(
                    codes::E0909,
                    format!(
                        "whole-crate binding `[rust.{package}]` (`exports = \"*\"`) cannot bind {} unsupported public item(s)",
                        items.len()
                    ),
                );
                parts.notes.extend(
                    items
                        .iter()
                        .map(|item| format!("unsupported `{}`: {}", item.rust_path, item.reason)),
                );
                parts.help(format!(
                    "replace `exports = \"*\"` with an explicit selection list in `[rust.{package}].exports` or provide a concrete Rust adapter"
                ))
            }
            Self::NamingCollision {
                package,
                finch_name,
                rust_paths,
            } => Parts::new(
                codes::E0910,
                format!(
                    "ambiguous Finch name `{finch_name}` in `[rust.{package}]` mapped from multiple Rust items: {}",
                    rust_paths.join(", ")
                ),
            )
            .help(format!(
                "disambiguate with `[rust.{package}].renames` in `finch.toml`"
            )),
            Self::InvalidRename {
                package,
                rust_path,
                target_name,
                reason,
            } => Parts::new(
                codes::E0911,
                format!(
                    "invalid rename `{rust_path}` -> `{target_name}` in `[rust.{package}]`: {reason}"
                ),
            ),
            Self::InvalidContract { package, message } => Parts::new(
                codes::E0912,
                format!("invalid FFI contract in `[rust.{package}]`: {message}"),
            ),
            Self::WrapperBuildFailed {
                package,
                manifest_path,
                status_code,
                stderr,
                ..
            } => {
                let code_desc = match status_code {
                    Some(c) => format!("exit status {c}"),
                    None => "terminated by signal".to_string(),
                };
                let mut parts = Parts::new(
                    codes::E0915,
                    format!(
                        "failed to build Rust wrapper staticlib for `[rust.{package}]` ({code_desc})"
                    ),
                );
                parts
                    .notes
                    .push(format!("wrapper manifest: {}", manifest_path.display()));
                let trimmed = stderr.trim();
                if !trimmed.is_empty() {
                    parts.notes.push(format!("cargo stderr:\n{trimmed}"));
                }
                parts.help(
                    "inspect the Rust dependency and `[rust.<pkg>]` configuration in `finch.toml`",
                )
            }
        }
    }
}

/// The text of the diagnostic without its code: the message, then each note
/// and the help on lines of their own, as the compiler prints them.
impl fmt::Display for BindgenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let parts = self.parts();
        f.write_str(&parts.message)?;
        for note in &parts.notes {
            write!(f, "\n  = note: {note}")?;
        }
        if let Some(help) = &parts.help {
            write!(f, "\n  = help: {help}")?;
        }
        Ok(())
    }
}

impl std::error::Error for BindgenError {}

#[cfg(test)]
mod tests {
    use super::*;

    /// A tool that prints the error as text says what the compiler's
    /// diagnostic says, so one failure has one wording.
    #[test]
    fn the_text_of_an_error_is_the_text_of_its_diagnostic() {
        let missing = BindgenError::MissingExport {
            package: "birds".into(),
            rust_path: "sing".into(),
        };
        let diag = missing.to_diagnostic();
        assert_eq!(diag.code, Some(codes::E0906));
        assert_eq!(
            missing.to_string(),
            "selected export `sing` in `[rust.birds]` was not found in the Rust crate\n  \
             = help: verify the path `sing` exists and is publicly exported by the crate"
        );
        assert!(missing.to_string().starts_with(&diag.message));

        let failed = BindgenError::WrapperBuildFailed {
            package: "birds".into(),
            manifest_path: PathBuf::from("/w/Cargo.toml"),
            status_code: Some(101),
            stdout: String::new(),
            stderr: "error: no such crate\n".into(),
        };
        assert_eq!(
            failed.to_string(),
            "failed to build Rust wrapper staticlib for `[rust.birds]` (exit status 101)\n  \
             = note: wrapper manifest: /w/Cargo.toml\n  \
             = note: cargo stderr:\nerror: no such crate\n  \
             = help: inspect the Rust dependency and `[rust.<pkg>]` configuration in `finch.toml`"
        );
        assert_eq!(failed.to_diagnostic().notes.len(), 2);
    }
}
