//! Shared command-line behavior for `finch doctest` and `finchc doctest`.
//! Keep mdBook's renderer probe separate from checking a chapter.

use super::{ColorMode, DoctestOptions, DriverError};
use std::path::PathBuf;

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DoctestArgs {
    pub path: Option<PathBuf>,
    pub run: bool,
    pub extended: bool,
    pub deny_warnings: bool,
    pub release: bool,
    pub runtime_lib: Option<PathBuf>,
    pub target: Option<String>,
    pub filter: Option<String>,
    pub mdbook_preprocessor: bool,
    pub mdbook_supports_renderer: Option<String>,
}

/// Each driver renders these using its own command name and diagnostics.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArgError {
    MissingValue(String),
    UnknownFlag(String),
    ExtraPath(String),
}

impl DoctestArgs {
    /// Return `None` when the user asks for help.
    pub fn parse(args: &[String]) -> Result<Option<Self>, ArgError> {
        let mut out = Self::default();
        let mut args = args.iter().map(String::as_str);
        while let Some(arg) = args.next() {
            let mut value = || {
                args.next()
                    .map(str::to_owned)
                    .ok_or_else(|| ArgError::MissingValue(arg.to_owned()))
            };
            match arg {
                "-h" | "--help" => return Ok(None),
                "--run" => out.run = true,
                "--extended" => out.extended = true,
                "--deny-warnings" => out.deny_warnings = true,
                "--release" => out.release = true,
                "--mdbook-preprocessor" => out.mdbook_preprocessor = true,
                "supports" if out.mdbook_preprocessor => {
                    out.mdbook_supports_renderer = Some(value()?)
                }
                "--runtime-lib" => out.runtime_lib = Some(value()?.into()),
                "--target" => out.target = Some(value()?),
                "--filter" => out.filter = Some(value()?),
                _ => {
                    if let Some(path) = arg.strip_prefix("--runtime-lib=") {
                        out.runtime_lib = Some(path.into());
                    } else if let Some(name) = arg.strip_prefix("--target=") {
                        out.target = Some(name.to_owned());
                    } else if let Some(filter) = arg.strip_prefix("--filter=") {
                        out.filter = Some(filter.to_owned());
                    } else if arg.starts_with('-') {
                        return Err(ArgError::UnknownFlag(arg.to_owned()));
                    } else if out.mdbook_preprocessor || out.path.is_some() {
                        return Err(ArgError::ExtraPath(arg.to_owned()));
                    } else {
                        out.path = Some(arg.into());
                    }
                }
            }
        }
        Ok(Some(out))
    }

    pub fn execute(self, color: ColorMode) -> Result<u8, DriverError> {
        if self.mdbook_supports_renderer.is_some() {
            return Ok(0);
        }
        super::execute(
            &DoctestOptions {
                path: self.path,
                run: self.run,
                extended: self.extended,
                deny_warnings: self.deny_warnings,
                release: self.release,
                runtime_lib: self.runtime_lib,
                target: self.target,
                filter: self.filter,
            },
            self.mdbook_preprocessor,
            color,
        )
    }
}

pub fn help(driver: &str) -> String {
    format!(
        "\
Usage: {driver} doctest [<path>] [options]

Check and lint Finch code blocks in Markdown.

Options:
  --extended                Include optional design lints, as in `{driver} lint --extended`
  --deny-warnings           Fail doctests with lint warnings (including in mdBook)
  --run                     Compile and execute runnable `finch` blocks (require exit code 0)
  --release                 Build executed doctests in release mode
  --runtime-lib <path>      Explicit path to `libfinch_rt.a`
  --target <name>           Select the target platform
  --filter <substr>         Run only doctests whose `<file>:<line> (doctest #<n>)` matches
  --mdbook-preprocessor     Run as an mdBook custom preprocessor (supports `[supports <renderer>]`)
  -h, --help                Show this help"
    )
}
