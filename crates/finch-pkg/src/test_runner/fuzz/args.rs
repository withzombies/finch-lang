//! The arguments of `finch fuzz` and its help.

use std::path::PathBuf;
use std::time::Duration;

use finchc::args::{ArgError, Args, Parsed};
use finchc::testing::RunOptions;

/// `finch fuzz [names...] [--for <time>] [--seed <number>] [--limit <time>] [--memory <size>] ...`
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FuzzArgs {
    /// Parts of the names of the tests, or none for all that draw values.
    pub names: Vec<String>,
    /// For all tests together.
    pub time: Duration,
    /// The most tries of each test.
    pub tries: Option<u64>,
    pub seed: Option<u64>,
    /// The most time and memory of one try.
    pub limit: Duration,
    pub memory: u64,
    pub jobs: Option<usize>,
    /// A package, or a folder without a manifest.
    pub path: Option<PathBuf>,
    pub offline: bool,
    pub package: Option<String>,
    pub workspace: bool,
    pub lib: bool,
    pub test: Option<String>,
    pub target: Option<String>,
    pub manifest_path: Option<PathBuf>,
    pub runtime_lib: Option<PathBuf>,
    pub verbose: bool,
}

impl Default for FuzzArgs {
    fn default() -> Self {
        Self {
            names: Vec::new(),
            time: Duration::from_secs(60),
            tries: None,
            seed: None,
            limit: Duration::from_secs(1),
            memory: 512 << 20,
            jobs: None,
            path: None,
            offline: false,
            package: None,
            workspace: false,
            lib: false,
            test: None,
            target: None,
            manifest_path: None,
            runtime_lib: None,
            verbose: false,
        }
    }
}

pub(crate) fn parse(args: &[String]) -> Parsed<FuzzArgs> {
    let mut out = FuzzArgs::default();
    // `--jobs`, `--seed` and `--tries` as `finch test` has them.
    let mut run = RunOptions::default();
    let mut args = Args::new(args);
    while let Some(arg) = args.advance() {
        match arg {
            "-h" | "--help" => return Ok(None),
            "--offline" => out.offline = true,
            "--workspace" => out.workspace = true,
            "--lib" => out.lib = true,
            "-v" | "--verbose" => out.verbose = true,
            _ if let Some(v) = args.value(&["--for"])? => out.time = time("--for", &v)?,
            _ if let Some(v) = args.value(&["--limit"])? => out.limit = time("--limit", &v)?,
            _ if let Some(v) = args.value(&["--memory"])? => out.memory = memory(&v)?,
            _ if is_shared(arg) && args.test_run(&mut run)? => {}
            _ if let Some(v) = args.value(&["-p", "--package"])? => out.package = Some(v),
            _ if let Some(v) = args.value(&["--path"])? => out.path = Some(v.into()),
            _ if let Some(v) = args.value(&["--test"])? => out.test = Some(v),
            _ if let Some(v) = args.value(&["--target"])? => out.target = Some(v),
            _ if let Some(v) = args.value(&["--manifest-path"])? => {
                out.manifest_path = Some(v.into());
            }
            _ if let Some(v) = args.value(&["--runtime-lib"])? => out.runtime_lib = Some(v.into()),
            _ if !arg.starts_with('-') => out.names.push(arg.to_owned()),
            _ => return Err(args.unexpected()),
        }
    }
    if out.lib && out.test.is_some() {
        return Err(ArgError::Conflict(
            "cannot combine `--lib` and `--test <name>`",
        ));
    }
    if out.path.is_some() && out.manifest_path.is_some() {
        return Err(ArgError::Conflict(
            "`--path` and `--manifest-path` both name the package",
        ));
    }
    (out.jobs, out.seed, out.tries) = (run.jobs, run.seed, run.tries);
    Ok(Some(out))
}

/// The other options of a test run have no meaning here.
fn is_shared(arg: &str) -> bool {
    ["-j", "--jobs", "--seed", "--tries"]
        .iter()
        .any(|name| arg.starts_with(name))
}

/// A number and its unit, such as `10m`.
fn with_unit<'a>(text: &'a str, units: &[(&'a str, u64)]) -> Option<u64> {
    let digits = text.find(|letter: char| !letter.is_ascii_digit())?;
    let (number, name) = text.split_at_checked(digits)?;
    let (_, unit) = units.iter().find(|(unit, _)| *unit == name)?;
    let number = number.parse::<u64>().ok()?.checked_mul(*unit)?;
    (number > 0).then_some(number)
}

fn time(flag: &'static str, text: &str) -> Result<Duration, ArgError> {
    let units = [("ms", 1), ("s", 1000), ("m", 60_000), ("h", 3_600_000)];
    let time = with_unit(text, &units).map(Duration::from_millis);
    time.ok_or(ArgError::InvalidValue {
        flag,
        expected: "a time such as `500ms`, `30s`, `10m` or `8h`",
    })
}

fn memory(text: &str) -> Result<u64, ArgError> {
    let units = [("KiB", 1 << 10), ("MiB", 1 << 20), ("GiB", 1 << 30)];
    with_unit(text, &units).ok_or(ArgError::InvalidValue {
        flag: "--memory",
        expected: "a size such as `64MiB` or `2GiB`",
    })
}

pub(crate) fn help() -> String {
    "Usage: finch fuzz [names...] [--for <time>] [--tries <count>] [--seed <number>] [--limit <time>] [--memory <size>] [--path <folder>] [-p <pkg>] [--workspace] [--lib] [--test <name>] [--jobs <count>] [--target <name>] [--offline] [--manifest-path <path>] [-v|--verbose]\n\nSearch for values with which the tests that take a `testing.Draw` fail. Values that reach new code are kept, changed and tried again. Give parts of names to search only for those tests. The program is always built with optimizations.\n\nA failure is made smaller and saved in `tests/failures/`. `finch test` runs it from then on, so commit the file with the repair. While a saved failure still fails, its test is not searched again. The exit code is 1 if a test failed.\n\n  --for     How long to search for all tests together, such as `10m`. The default is one minute\n  --tries   The most tries of each test. The time still counts\n  --seed    Begin with these values. Without it each run has others, and prints its seed\n  --limit   The most time for one try. The default is `1s`\n  --memory  The most memory for one try. The default is `512MiB`\n  --path    A package, or a folder of sources without a manifest\n\nValues that were worth keeping are in `target/fuzz/`, and the next run begins with them. This folder can be deleted.\n".to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(args: &[&str]) -> Result<FuzzArgs, String> {
        let args: Vec<_> = args.iter().map(|arg| (*arg).to_owned()).collect();
        match parse(&args) {
            Ok(args) => Ok(args.unwrap()),
            Err(ArgError::InvalidValue { flag, .. }) => Err(flag.to_owned()),
            Err(error) => Err(format!("{error:?}")),
        }
    }

    #[test]
    fn times_and_sizes_have_units() {
        let args = read(&["leads", "--for", "10m", "--limit=500ms", "--memory", "2GiB"]).unwrap();
        let expected = FuzzArgs {
            names: vec!["leads".into()],
            time: Duration::from_secs(600),
            limit: Duration::from_millis(500),
            memory: 2 << 30,
            ..FuzzArgs::default()
        };
        assert_eq!(args, expected);
        for (flag, value) in [
            ("--for", "10"),
            ("--for", "0s"),
            ("--for", "m"),
            ("--limit", "1.5s"),
            ("--memory", "512MB"),
            ("--memory", "99999999999GiB"),
        ] {
            assert_eq!(read(&[flag, value]), Err(flag.to_owned()), "{value}");
        }
    }

    #[test]
    fn it_takes_no_options_that_do_nothing() {
        let args = read(&["--seed", "7", "-j", "2", "--tries", "9"]).unwrap();
        assert_eq!(
            (args.seed, args.jobs, args.tries),
            (Some(7), Some(2), Some(9))
        );
        for option in ["--repeat", "--deny-skips", "--release"] {
            assert!(read(&[option, "2"]).is_err(), "{option}");
        }
        assert!(read(&["--path", "a", "--manifest-path", "b"]).is_err());
        assert!(read(&["--lib", "--test", "b"]).is_err());
    }
}
