//! Error types and diagnostic conversions for Cranelift code generation and linking.

use core::fmt;
use std::path::PathBuf;

use finch_abi::TargetError;
use finch_diagnostics::{Diagnostic, DiagnosticCode, Label, Span};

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

impl CodegenError {
    /// Converts this codegen error into a structured [`Diagnostic`].
    pub fn to_diagnostic(&self) -> Diagnostic {
        match self {
            Self::UnsupportedTarget(err) => {
                Diagnostic::error(err.to_string()).with_code(DiagnosticCode::new("E9001"))
            }
            Self::IsaConfig(msg) => Diagnostic::error(format!("ISA configuration failed: {msg}"))
                .with_code(DiagnosticCode::new("E9002")),
            Self::Module(msg) => Diagnostic::error(format!("object emission failed: {msg}"))
                .with_code(DiagnosticCode::new("E9003")),
            Self::ClifVerify {
                symbol, details, ..
            } => Diagnostic::error(format!(
                "Cranelift IR verification failed for `{symbol}`: {details}"
            ))
            .with_code(DiagnosticCode::new("E9004")),
            Self::InvalidMir {
                function,
                message,
                span,
            } => {
                let mut diag = Diagnostic::error(format!("invalid MIR in `{function}`: {message}"))
                    .with_code(DiagnosticCode::new("E9005"));
                if !span.is_dummy() {
                    diag = diag.with_label(Label::primary(*span, message.clone()));
                }
                diag
            }
            Self::Unsupported { message, span } => {
                let mut diag =
                    Diagnostic::error(message.clone()).with_code(DiagnosticCode::new("E9006"));
                if !span.is_dummy() {
                    diag = diag.with_label(Label::primary(*span, message.clone()));
                }
                diag
            }
            Self::MirVerification(details) => {
                Diagnostic::error(format!("MIR verification failed before codegen: {details}"))
                    .with_code(DiagnosticCode::new("E9007"))
            }
        }
    }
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

impl LinkError {
    /// Converts this link error into a structured [`Diagnostic`].
    pub fn to_diagnostic(&self) -> Diagnostic {
        match self {
            Self::MissingRuntimeLibrary { path } => Diagnostic::error(format!(
                "missing Finch runtime library `{}`: build `finch-rt` (`cargo build -p finch-rt`) or pass a valid runtime archive path",
                path.display()
            ))
            .with_code(DiagnosticCode::new("E9101")),
            Self::MissingLibrary { path } => {
                Diagnostic::error(format!("missing static library `{}`", path.display()))
                    .with_code(DiagnosticCode::new("E9102"))
            }
            Self::NoObjects => Diagnostic::error("linker invoked with no input object files")
                .with_code(DiagnosticCode::new("E9103")),
            Self::Io {
                action,
                path,
                source,
            } => Diagnostic::error(format!("failed to {action} `{}`: {source}", path.display()))
                .with_code(DiagnosticCode::new("E9104")),
            Self::SpawnDriver { driver, source } => {
                Diagnostic::error(format!("failed to invoke linker driver `{driver}`: {source}"))
                    .with_code(DiagnosticCode::new("E9105"))
            }
            Self::LinkerFailed {
                driver,
                status_code,
                stderr,
                ..
            } => {
                let code_desc = status_code
                    .map(|c| format!("exit code {c}"))
                    .unwrap_or_else(|| "terminated by signal".to_owned());
                let trimmed = stderr.trim();
                let msg = if trimmed.is_empty() {
                    format!("linker `{driver}` failed ({code_desc})")
                } else {
                    format!("linker `{driver}` failed ({code_desc}):\n{trimmed}")
                };
                Diagnostic::error(msg).with_code(DiagnosticCode::new("E9106"))
            }
        }
    }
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
