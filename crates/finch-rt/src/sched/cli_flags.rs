//! Startup runtime flag parsing (`--finch-par-map-default=N`) and argument splitting.
//!
//! Per historical design archive: `book/plan.md` (Bounded map test):
//! - Default `parMap` concurrency limit is `1024` when omitted.
//! - `--finch-par-map-default=N` sets the process-wide default for omitted `limit:`
//!   arguments (including values above `1024`).
//! - Nonpositive (`<= 0`), missing, or malformed values are rejected before `finch_main`
//!   starts.
//! - Application arguments after `--` are left completely untouched.

use std::fmt;
use std::sync::atomic::{AtomicUsize, Ordering};

/// Default `parMap` slot limit when `--finch-par-map-default` is not passed.
pub const DEFAULT_PAR_MAP_LIMIT: usize = 1024;

/// Canonical CLI flag prefix for the default `parMap` parallelism limit.
pub const PAR_MAP_DEFAULT_FLAG: &str = "--finch-par-map-default";

static GLOBAL_PAR_MAP_DEFAULT: AtomicUsize = AtomicUsize::new(DEFAULT_PAR_MAP_LIMIT);

/// Parsed runtime startup configuration plus untouched application arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeFlags {
    /// Configured default slot limit for `parMap` calls omitting `limit:`.
    pub par_map_default: usize,
    /// Remaining arguments forwarded verbatim to the Finch application.
    pub app_args: Vec<String>,
}

impl Default for RuntimeFlags {
    fn default() -> Self {
        Self {
            par_map_default: DEFAULT_PAR_MAP_LIMIT,
            app_args: Vec::new(),
        }
    }
}

/// Errors reported when validating Finch runtime startup flags before `finch_main`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FlagError {
    /// `--finch-par-map-default` was passed without `=<N>` or with a non-positive/malformed value.
    InvalidParMapDefault { raw: String, reason: String },
    /// An unrecognized `--finch-*` runtime flag was supplied before `--`.
    UnknownRuntimeFlag { flag: String },
}

impl fmt::Display for FlagError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidParMapDefault { raw, reason } => {
                write!(f, "invalid runtime flag `{raw}`: {reason}")
            }
            Self::UnknownRuntimeFlag { flag } => {
                write!(f, "unknown Finch runtime flag `{flag}`")
            }
        }
    }
}

impl std::error::Error for FlagError {}

/// Returns the active process-wide `parMap` default limit.
pub fn current_par_map_default() -> usize {
    GLOBAL_PAR_MAP_DEFAULT.load(Ordering::Acquire)
}

/// Installs a validated `parMap` default limit globally (must be `>= 1`).
///
/// # Panics
/// Panics if `limit == 0`.
pub fn set_par_map_default(limit: usize) {
    assert!(limit > 0, "parMap default limit must be positive");
    GLOBAL_PAR_MAP_DEFAULT.store(limit, Ordering::Release);
}

/// Parses runtime startup flags from an iterator of arguments *excluding* `argv[0]`.
///
/// Any arguments appearing after the first standalone `"--"` separator are copied
/// verbatim into `RuntimeFlags::app_args` without inspecting them as runtime flags.
pub fn parse_runtime_args<I, S>(args: I) -> Result<RuntimeFlags, FlagError>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut par_map_default = DEFAULT_PAR_MAP_LIMIT;
    let mut app_args = Vec::new();
    let mut passthrough = false;

    for raw_arg in args {
        let arg = raw_arg.as_ref();
        if passthrough {
            app_args.push(arg.to_owned());
            continue;
        }
        if arg == "--" {
            passthrough = true;
            continue;
        }

        if arg == PAR_MAP_DEFAULT_FLAG {
            return Err(FlagError::InvalidParMapDefault {
                raw: arg.to_owned(),
                reason: "expected `=N` with a positive integer".to_owned(),
            });
        }

        if let Some(value) = arg.strip_prefix("--finch-par-map-default=") {
            let parsed = parse_positive_usize(arg, value)?;
            par_map_default = parsed;
            continue;
        }

        if arg.starts_with("--finch-") {
            return Err(FlagError::UnknownRuntimeFlag {
                flag: arg.to_owned(),
            });
        }

        app_args.push(arg.to_owned());
    }

    Ok(RuntimeFlags {
        par_map_default,
        app_args,
    })
}

/// Reads entry `idx` from a C `argc`/`argv` vector with bounds and null-pointer guards.
///
/// # Safety
/// If `argc > 0` and `argv` is non-null, `argv` must point to `argc` readable entries.
// KANI: proof_cli_flags_parse_c_argv_null_and_bounds
pub(crate) unsafe fn c_argv_entry(
    argc: i32,
    argv: *const *const libc::c_char,
    idx: usize,
) -> Option<*const libc::c_char> {
    if argc <= 0 || argv.is_null() || idx >= argc as usize {
        return None;
    }
    // SAFETY: Caller guarantees `argv` has `argc` valid entries and `idx < argc`.
    // KANI: proof_cli_flags_parse_c_argv_null_and_bounds
    let arg_ptr = unsafe { *argv.add(idx) };
    if arg_ptr.is_null() {
        None
    } else {
        Some(arg_ptr)
    }
}

/// Parses raw C `argc`/`argv` (skipping `argv[0]` program name).
///
/// # Safety
/// - If `argc > 0`, `argv` must be non-null and point to `argc` valid NUL-terminated
///   C string pointers.
// KANI: proof_cli_flags_parse_c_argv_null_and_bounds
pub unsafe fn parse_c_argv(
    argc: i32,
    argv: *const *const libc::c_char,
) -> Result<RuntimeFlags, FlagError> {
    if argc <= 1 || argv.is_null() {
        return Ok(RuntimeFlags::default());
    }

    let count = argc as usize;
    let mut owned = Vec::with_capacity(count.saturating_sub(1));
    for idx in 1..count {
        // SAFETY: Caller guarantees `argv` has `argc` valid entries for `0..count`.
        // KANI: proof_cli_flags_parse_c_argv_null_and_bounds
        let Some(arg_ptr) = (unsafe { c_argv_entry(argc, argv, idx) }) else {
            continue;
        };
        // SAFETY: Caller guarantees each non-null `argv[idx]` points to a valid NUL-terminated C string.
        // KANI: proof_cli_flags_parse_c_argv_null_and_bounds
        let cstr = unsafe { std::ffi::CStr::from_ptr(arg_ptr) };
        let text = cstr.to_str().map_err(|_| FlagError::InvalidParMapDefault {
            raw: cstr.to_string_lossy().into_owned(),
            reason: "argument is not valid UTF-8".to_owned(),
        })?;
        owned.push(text.to_owned());
    }

    parse_runtime_args(owned)
}

fn parse_positive_usize(raw: &str, value: &str) -> Result<usize, FlagError> {
    if value.is_empty() {
        return Err(FlagError::InvalidParMapDefault {
            raw: raw.to_owned(),
            reason: "value must not be empty".to_owned(),
        });
    }
    if value.starts_with('-') {
        return Err(FlagError::InvalidParMapDefault {
            raw: raw.to_owned(),
            reason: "value must be a positive integer greater than 0".to_owned(),
        });
    }
    if value.starts_with('+') {
        return Err(FlagError::InvalidParMapDefault {
            raw: raw.to_owned(),
            reason: "leading `+` is not permitted; pass an unsigned decimal integer".to_owned(),
        });
    }
    let parsed = value
        .parse::<usize>()
        .map_err(|err| FlagError::InvalidParMapDefault {
            raw: raw.to_owned(),
            reason: format!("invalid integer `{value}`: {err}"),
        })?;
    if parsed == 0 {
        return Err(FlagError::InvalidParMapDefault {
            raw: raw.to_owned(),
            reason: "value must be greater than 0".to_owned(),
        });
    }
    Ok(parsed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_limit_without_flags() {
        let flags = parse_runtime_args(["hello", "world"]).unwrap();
        assert_eq!(flags.par_map_default, 1024);
        assert_eq!(flags.app_args, vec!["hello", "world"]);
    }

    #[test]
    fn parses_custom_and_above_default_limits() {
        let flags = parse_runtime_args(["--finch-par-map-default=4", "input.txt"]).unwrap();
        assert_eq!(flags.par_map_default, 4);
        assert_eq!(flags.app_args, vec!["input.txt"]);

        let large = parse_runtime_args(["--finch-par-map-default=4096"]).unwrap();
        assert_eq!(large.par_map_default, 4096);
        assert!(large.app_args.is_empty());
    }

    #[test]
    fn preserves_everything_after_double_dash() {
        let flags = parse_runtime_args([
            "--finch-par-map-default=8",
            "--",
            "--finch-par-map-default=0",
            "--finch-unknown=1",
            "-v",
        ])
        .unwrap();
        assert_eq!(flags.par_map_default, 8);
        assert_eq!(
            flags.app_args,
            vec!["--finch-par-map-default=0", "--finch-unknown=1", "-v"]
        );
    }

    #[test]
    fn rejects_zero_negative_malformed_and_unknown_flags() {
        assert!(parse_runtime_args(["--finch-par-map-default=0"]).is_err());
        assert!(parse_runtime_args(["--finch-par-map-default=-4"]).is_err());
        assert!(parse_runtime_args(["--finch-par-map-default=+4"]).is_err());
        assert!(parse_runtime_args(["--finch-par-map-default=abc"]).is_err());
        assert!(parse_runtime_args(["--finch-par-map-default="]).is_err());
        assert!(parse_runtime_args(["--finch-par-map-default"]).is_err());
        assert!(matches!(
            parse_runtime_args(["--finch-bogus=1"]),
            Err(FlagError::UnknownRuntimeFlag { .. })
        ));
    }
}
