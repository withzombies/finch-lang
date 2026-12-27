//! Why a manifest cannot be used.

use std::path::PathBuf;

use finch_abi::TargetError;

/// A failure to read or accept `finch.toml`. The binding generator wraps it
/// in its `BindgenError`, whose table holds the code and the wording of each
/// case, so that one failure has one text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// The target is not one that Finch builds for.
    UnsupportedTarget(TargetError),
    /// The file could not be read.
    Io {
        /// Path that failed to be read.
        path: PathBuf,
        /// Underlying OS error description.
        message: String,
    },
    /// The file is not TOML or does not fit the schema.
    Parse {
        /// Parser error message.
        message: String,
    },
    /// The file breaks a rule of the schema.
    Validation {
        /// The `[rust.<pkg>]` package that the rule is about, if one.
        package: Option<String>,
        /// Validation failure description.
        message: String,
    },
    /// A rename in `[rust.<pkg>]` gives a name that Finch cannot use.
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
}

impl From<TargetError> for Error {
    fn from(err: TargetError) -> Self {
        Self::UnsupportedTarget(err)
    }
}
