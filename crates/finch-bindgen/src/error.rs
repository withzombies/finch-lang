//! Structured error types and diagnostic conversions for `finch-bindgen`.

use core::fmt;
use std::path::PathBuf;

use finch_abi::TargetError;
use finch_diagnostics::Diagnostic;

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

impl fmt::Display for UnsupportedItemInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "`{}`: {} ({})",
            self.rust_path, self.reason, self.suggestion
        )
    }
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
    /// Failed to serialize or deserialize a summary or API snapshot.
    Serialization {
        /// Underlying serializer error message.
        message: String,
    },
    /// Summary compatibility check failed (target, ABI version, or fingerprint mismatch).
    SummaryMismatch {
        /// Field that mismatched (`target`, `abi_version`, or `fingerprint`).
        field: &'static str,
        /// Expected value.
        expected: String,
        /// Actual value found in the summary.
        actual: String,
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

impl BindgenError {
    /// Converts this bindgen error into a structured compiler [`Diagnostic`].
    pub fn to_diagnostic(&self) -> Diagnostic {
        match self {
            Self::UnsupportedTarget(err) => Diagnostic::error(err.to_string()).with_code("E0901"),
            Self::Io { path, message } => {
                Diagnostic::error(format!("I/O error at `{}`: {message}", path.display()))
                    .with_code("E0902")
            }
            Self::ManifestParse { message } => {
                Diagnostic::error(format!("failed to parse `finch.toml`: {message}"))
                    .with_code("E0903")
            }
            Self::ManifestValidation { package, message } => {
                let prefix = match package {
                    Some(pkg) => format!("invalid `[rust.{pkg}]` configuration: "),
                    None => String::from("invalid `finch.toml` configuration: "),
                };
                Diagnostic::error(format!("{prefix}{message}")).with_code("E0904")
            }
            Self::InventoryParse { path, message } => Diagnostic::error(format!(
                "failed to inspect Rust crate inventory at `{}`: {message}",
                path.display()
            ))
            .with_code("E0905"),
            Self::MissingExport { package, rust_path } => Diagnostic::error(format!(
                "selected export `{rust_path}` in `[rust.{package}]` was not found in the Rust crate"
            ))
            .with_code("E0906")
            .with_help(format!(
                "verify the path `{rust_path}` exists and is publicly exported by the crate"
            )),
            Self::PrivateExport { package, rust_path } => Diagnostic::error(format!(
                "selected export `{rust_path}` in `[rust.{package}]` is private and cannot be exported"
            ))
            .with_code("E0907")
            .with_help(
                "mark the item `pub` in the Rust crate or wrap it in a companion adapter crate",
            ),
            Self::UnsupportedItem { package, item } => Diagnostic::error(format!(
                "unsupported Rust export `{}` in `[rust.{package}]`: {}",
                item.rust_path, item.reason
            ))
            .with_code("E0908")
            .with_help(item.suggestion.clone()),
            Self::UnsupportedWholeCrateItems { package, items } => {
                let mut diag = Diagnostic::error(format!(
                    "whole-crate binding `[rust.{package}]` (`exports = \"*\"`) cannot bind {} unsupported public item(s)",
                    items.len()
                ))
                .with_code("E0909");
                for item in items {
                    diag = diag.with_note(format!("unsupported `{}`: {}", item.rust_path, item.reason));
                }
                diag.with_help(format!(
                    "replace `exports = \"*\"` with an explicit selection list in `[rust.{package}].exports` or provide a concrete Rust adapter"
                ))
            }
            Self::NamingCollision {
                package,
                finch_name,
                rust_paths,
            } => Diagnostic::error(format!(
                "ambiguous Finch name `{finch_name}` in `[rust.{package}]` mapped from multiple Rust items: {}",
                rust_paths.join(", ")
            ))
            .with_code("E0910")
            .with_help(format!(
                "disambiguate with `[rust.{package}].renames` in `finch.toml`"
            )),
            Self::InvalidRename {
                package,
                rust_path,
                target_name,
                reason,
            } => Diagnostic::error(format!(
                "invalid rename `{rust_path}` -> `{target_name}` in `[rust.{package}]`: {reason}"
            ))
            .with_code("E0911"),
            Self::InvalidContract { package, message } => Diagnostic::error(format!(
                "invalid FFI contract in `[rust.{package}]`: {message}"
            ))
            .with_code("E0912"),
            Self::Serialization { message } => {
                Diagnostic::error(format!("binding metadata serialization error: {message}"))
                    .with_code("E0913")
            }
            Self::SummaryMismatch {
                field,
                expected,
                actual,
            } => Diagnostic::error(format!(
                "binding summary `{field}` mismatch: expected `{expected}`, found `{actual}`"
            ))
            .with_code("E0914")
            .with_help("regenerate the Rust wrapper shim and `.meta` summary"),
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
                let mut diag = Diagnostic::error(format!(
                    "failed to build Rust wrapper staticlib for `[rust.{package}]` ({code_desc})"
                ))
                .with_code("E0915")
                .with_note(format!("wrapper manifest: {}", manifest_path.display()));
                let trimmed = stderr.trim();
                if !trimmed.is_empty() {
                    diag = diag.with_note(format!("cargo stderr:\n{trimmed}"));
                }
                diag.with_help(
                    "inspect the Rust dependency and `[rust.<pkg>]` configuration in `finch.toml`",
                )
            }
        }
    }
}

impl fmt::Display for BindgenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedTarget(err) => write!(f, "{err}"),
            Self::Io { path, message } => {
                write!(f, "I/O error at `{}`: {message}", path.display())
            }
            Self::ManifestParse { message } => {
                write!(f, "failed to parse `finch.toml`: {message}")
            }
            Self::ManifestValidation { package, message } => match package {
                Some(pkg) => write!(f, "invalid `[rust.{pkg}]`: {message}"),
                None => write!(f, "invalid `finch.toml`: {message}"),
            },
            Self::InventoryParse { path, message } => {
                write!(
                    f,
                    "failed to parse Rust inventory `{}`: {message}",
                    path.display()
                )
            }
            Self::MissingExport { package, rust_path } => {
                write!(
                    f,
                    "selected export `{rust_path}` in `[rust.{package}]` does not exist"
                )
            }
            Self::PrivateExport { package, rust_path } => {
                write!(
                    f,
                    "selected export `{rust_path}` in `[rust.{package}]` is private"
                )
            }
            Self::UnsupportedItem { package, item } => {
                write!(f, "unsupported export in `[rust.{package}]`: {item}")
            }
            Self::UnsupportedWholeCrateItems { package, items } => {
                write!(
                    f,
                    "whole-crate export (`exports = \"*\"`) for `[rust.{package}]` failed with {} unsupported public item(s): ",
                    items.len()
                )?;
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        write!(f, "; ")?;
                    }
                    write!(f, "{item}")?;
                }
                Ok(())
            }
            Self::NamingCollision {
                package,
                finch_name,
                rust_paths,
            } => {
                write!(
                    f,
                    "naming collision in `[rust.{package}]`: `{finch_name}` produced by {}",
                    rust_paths.join(", ")
                )
            }
            Self::InvalidRename {
                package,
                rust_path,
                target_name,
                reason,
            } => {
                write!(
                    f,
                    "invalid rename `{rust_path}` -> `{target_name}` in `[rust.{package}]`: {reason}"
                )
            }
            Self::InvalidContract { package, message } => {
                write!(f, "invalid contract in `[rust.{package}]`: {message}")
            }
            Self::Serialization { message } => {
                write!(f, "binding serialization error: {message}")
            }
            Self::SummaryMismatch {
                field,
                expected,
                actual,
            } => {
                write!(
                    f,
                    "binding summary `{field}` mismatch: expected `{expected}`, found `{actual}`"
                )
            }
            Self::WrapperBuildFailed {
                package,
                manifest_path,
                status_code,
                stderr,
                ..
            } => {
                write!(
                    f,
                    "failed to build Rust wrapper staticlib for `[rust.{package}]` at `{}` (status: {:?}): {}",
                    manifest_path.display(),
                    status_code,
                    stderr.trim()
                )
            }
        }
    }
}

impl std::error::Error for BindgenError {}
