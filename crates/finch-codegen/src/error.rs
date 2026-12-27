//! Error types for Cranelift code generation and linking.

use core::fmt;
use std::path::PathBuf;

use finch_abi::TargetError;
use finch_diagnostics::Span;

/// Error produced during target selection, layout calculation, MIR lowering,
/// Cranelift verification, or object emission.
#[derive(Debug)]
pub enum CodegenError {
    /// Target OS/architecture is not one of Finch's three supported platforms.
    UnsupportedTarget(TargetError),
    /// Cranelift ISA or flag configuration failed.
    IsaConfig(String),
    /// Cranelift module declaration, definition, or object emission failed.
    Module(String),
    /// Cranelift IR verifier rejected a generated function.
    ClifVerify {
        /// Function symbol that failed verification.
        symbol: String,
        /// Verifier error text.
        details: String,
        /// Generated CLIF IR for debugging.
        clif: String,
    },
    /// Invalid or malformed MIR encountered during lowering.
    InvalidMir {
        /// Function symbol (or `"<module>"`).
        function: String,
        /// Human-readable reason.
        message: String,
        /// Source span if available.
        span: Span,
    },
    /// A MIR feature or layout exceeded backend limits.
    Unsupported {
        /// Human-readable reason.
        message: String,
        /// Source span if available.
        span: Span,
    },
    /// MIR verification failed prior to code generation.
    MirVerification(String),
}

impl From<TargetError> for CodegenError {
    fn from(err: TargetError) -> Self {
        Self::UnsupportedTarget(err)
    }
}

impl From<cranelift_module::ModuleError> for CodegenError {
    fn from(err: cranelift_module::ModuleError) -> Self {
        Self::Module(err.to_string())
    }
}

impl fmt::Display for CodegenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedTarget(err) => write!(f, "{err}"),
            Self::IsaConfig(msg) => write!(f, "Cranelift ISA configuration error: {msg}"),
            Self::Module(msg) => write!(f, "Cranelift module error: {msg}"),
            Self::ClifVerify {
                symbol, details, ..
            } => write!(
                f,
                "Cranelift IR verification failed for `{symbol}`: {details}"
            ),
            Self::InvalidMir {
                function, message, ..
            } => write!(f, "invalid MIR in `{function}`: {message}"),
            Self::Unsupported { message, .. } => {
                write!(f, "unsupported codegen construct: {message}")
            }
            Self::MirVerification(msg) => write!(f, "MIR verification failed: {msg}"),
        }
    }
}

impl std::error::Error for CodegenError {}

/// Error produced when writing object files or invoking the host platform linker.
#[derive(Debug)]
pub enum LinkError {
    /// Required runtime static archive (`libfinch_rt.a`) does not exist at the configured path.
    MissingRuntimeLibrary {
        /// Expected runtime library path.
        path: PathBuf,
    },
    /// An additional static archive (e.g. a Rust FFI wrapper library) does not exist.
    MissingLibrary {
        /// Missing archive path.
        path: PathBuf,
    },
    /// No object files were provided to link.
    NoObjects,
    /// Filesystem I/O error creating temp files or installing the final executable.
    Io {
        /// Short description of the failed operation.
        action: &'static str,
        /// Relevant file path.
        path: PathBuf,
        /// Underlying OS error.
        source: std::io::Error,
    },
    /// Spawning the platform C compiler / linker driver failed.
    SpawnDriver {
        /// Linker driver command (e.g. `"cc"`).
        driver: String,
        /// Underlying OS error.
        source: std::io::Error,
    },
    /// The platform linker exited with a non-zero status.
    LinkerFailed {
        /// Linker driver command.
        driver: String,
        /// Exit code if terminated normally.
        status_code: Option<i32>,
        /// Captured standard output.
        stdout: String,
        /// Captured standard error.
        stderr: String,
    },
}

impl fmt::Display for LinkError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingRuntimeLibrary { path } => write!(
                f,
                "missing Finch runtime library `{}` (expected `libfinch_rt.a`)",
                path.display()
            ),
            Self::MissingLibrary { path } => {
                write!(f, "missing static library `{}`", path.display())
            }
            Self::NoObjects => write!(f, "no object files supplied to linker"),
            Self::Io {
                action,
                path,
                source,
            } => write!(f, "failed to {action} `{}`: {source}", path.display()),
            Self::SpawnDriver { driver, source } => {
                write!(f, "failed to spawn linker driver `{driver}`: {source}")
            }
            Self::LinkerFailed {
                driver,
                status_code,
                stderr,
                ..
            } => {
                let code = status_code
                    .map(|c| c.to_string())
                    .unwrap_or_else(|| "signal".to_owned());
                write!(
                    f,
                    "linker `{driver}` failed (status {code}): {}",
                    stderr.trim()
                )
            }
        }
    }
}

impl std::error::Error for LinkError {}
