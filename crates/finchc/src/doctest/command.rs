//! Shared command-line behavior for `finch doctest` and `finchc doctest`.
//! Keep mdBook's renderer probe separate from checking a chapter.

use crate::args::{Args, Parsed};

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

impl DoctestArgs {
    pub fn parse(args: &[String]) -> Parsed<Self> {
        let mut out = Self::default();
        let mut args = Args::new(args);
        while let Some(arg) = args.advance() {
            match arg {
                "-h" | "--help" => return Ok(None),
                "--run" => out.run = true,
                "--extended" => out.extended = true,
                "--deny-warnings" => out.deny_warnings = true,
                "--release" => out.release = true,
                "--mdbook-preprocessor" => out.mdbook_preprocessor = true,
                "supports" if out.mdbook_preprocessor => {
                    out.mdbook_supports_renderer = Some(args.following()?);
                }
                _ if let Some(v) = args.value(&["--runtime-lib"])? => {
                    out.runtime_lib = Some(v.into());
                }
                _ if let Some(v) = args.value(&["--target"])? => out.target = Some(v),
                _ if let Some(v) = args.value(&["--filter"])? => out.filter = Some(v),
                _ if out.mdbook_preprocessor => return Err(args.unexpected()),
                _ => args.positional(&mut out.path)?,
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
