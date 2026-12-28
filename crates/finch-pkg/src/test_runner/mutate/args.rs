//! The arguments of `finch mutate` and its help.

use std::path::PathBuf;

use finch_mutate::Kind;
use finchc::args::{ArgError, Args, Parsed};
use finchc::testing::RunOptions;

/// `finch mutate [path] [--only <kinds>] [--also <kinds>] [--all] [--list] [--deny-missed] ...`
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MutateArgs {
    /// A package, a file or folder in its `src`, or a folder without a manifest.
    pub path: Option<PathBuf>,
    pub kinds: Vec<Kind>,
    /// Show every change that no test noticed, and not only one for each line.
    pub all: bool,
    pub list: bool,
    pub deny_missed: bool,
    /// Only change lines that differ from this branch.
    pub changed: Option<String>,
    pub jobs: Option<usize>,
    pub offline: bool,
    pub package: Option<String>,
    pub workspace: bool,
    pub lib: bool,
    pub test: Option<String>,
    pub release: bool,
    pub target: Option<String>,
    pub manifest_path: Option<PathBuf>,
    pub runtime_lib: Option<PathBuf>,
    pub verbose: bool,
}

impl Default for MutateArgs {
    fn default() -> Self {
        Self {
            path: None,
            kinds: Kind::default_set(),
            all: false,
            list: false,
            deny_missed: false,
            changed: None,
            jobs: None,
            offline: false,
            package: None,
            workspace: false,
            lib: false,
            test: None,
            release: false,
            target: None,
            manifest_path: None,
            runtime_lib: None,
            verbose: false,
        }
    }
}

pub(crate) fn parse(args: &[String]) -> Parsed<MutateArgs> {
    let mut out = MutateArgs::default();
    let mut only = None;
    let mut also = Vec::new();
    // `--jobs` as `finch test` has it.
    let mut run = RunOptions::default();
    let mut args = Args::new(args);
    while let Some(arg) = args.advance() {
        match arg {
            "-h" | "--help" => return Ok(None),
            "--all" => out.all = true,
            "--list" => out.list = true,
            "--deny-missed" => out.deny_missed = true,
            "--offline" => out.offline = true,
            "--workspace" => out.workspace = true,
            "--lib" => out.lib = true,
            "--release" => out.release = true,
            "-v" | "--verbose" => out.verbose = true,
            _ if let Some(names) = args.value(&["--only"])? => {
                only.get_or_insert_with(Vec::new)
                    .extend(kinds("--only", &names)?);
            }
            _ if let Some(names) = args.value(&["--also"])? => {
                also.extend(kinds("--also", &names)?)
            }
            _ if is_jobs(arg) && args.test_run(&mut run)? => {}
            _ if let Some(v) = args.value(&["-p", "--package"])? => out.package = Some(v),
            _ if let Some(v) = args.value(&["--changed"])? => out.changed = Some(v),
            _ if let Some(v) = args.value(&["--test"])? => out.test = Some(v),
            _ if let Some(v) = args.value(&["--target"])? => out.target = Some(v),
            _ if let Some(v) = args.value(&["--manifest-path"])? => {
                out.manifest_path = Some(v.into());
            }
            _ if let Some(v) = args.value(&["--runtime-lib"])? => out.runtime_lib = Some(v.into()),
            _ => args.positional(&mut out.path)?,
        }
    }
    if out.lib && out.test.is_some() {
        return Err(ArgError::Conflict(
            "cannot combine `--lib` and `--test <name>`",
        ));
    }
    if out.path.is_some() && out.manifest_path.is_some() {
        return Err(ArgError::Conflict(
            "a path and `--manifest-path` both name the package",
        ));
    }
    out.jobs = run.jobs;
    if let Some(only) = only {
        out.kinds = only;
    }
    out.kinds.extend(also);
    out.kinds.sort();
    out.kinds.dedup();
    Ok(Some(out))
}

/// The other options of a test run have no meaning here.
fn is_jobs(arg: &str) -> bool {
    arg.starts_with("--jobs") || arg.starts_with("-j")
}

/// The kinds in a list such as `border,equal`.
fn kinds(flag: &'static str, names: &str) -> Result<Vec<Kind>, ArgError> {
    let kind = |name: &str| {
        Kind::named(name.trim()).ok_or(ArgError::InvalidValue {
            flag,
            expected: "names of kinds with commas between them. `finch help mutate` lists them",
        })
    };
    names.split(',').map(kind).collect()
}

pub(crate) fn help() -> String {
    let mut help = String::from(
        "Usage: finch mutate [path] [--only <kinds>] [--also <kinds>] [--all] [--list] [--deny-missed] [--changed <branch>] [-p <pkg>] [--workspace] [--lib] [--test <name>] [--jobs <count>] [--release] [--target <name>] [--offline] [--manifest-path <path>] [-v|--verbose]\n\nChange the code of a package in small ways and tell which changes no test notices. Each entry names a line and what could stand there. Then a test is missing, or the change makes no difference to anybody. Tests and other packages never change. The path can name a package, a file or folder in its `src`, or a folder of sources without a manifest.\n\nWithout a change, all tests have to pass. If a change makes no difference, say so above the line, for example with `// finch-mutate: allow(border)`.\n  --only         Only these kinds, with commas between them\n  --also         These kinds besides the usual ones\n  --all          Every change that no test noticed, and not only the first of each line\n  --list         Show the changes and run nothing\n  --deny-missed  Exit 1 if no test noticed some change\n  --changed      Only lines that differ from this branch, committed or not\n\nKinds:\n",
    );
    for kind in Kind::all() {
        let asked = if kind.runs() {
            ""
        } else {
            " (only if asked for)"
        };
        let change = kind.change().replace("\\|", "|");
        help.push_str(&format!("  {:<11} {change}{asked}\n", kind.name()));
    }
    help
}
