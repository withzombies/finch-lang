//! Command-line argument parser and help text for the Cargo-style `finch` CLI.

use core::fmt;
use finchc::args::{ArgError, Args, Parsed};
pub use finchc::doctest::command::DoctestArgs;
use finchc::testing::RunOptions;
use std::path::PathBuf;

use crate::edit::{AddArgs, UpdateArgs};
use crate::fetch::Pick;
use crate::scaffold::TemplateKind;
use crate::test_runner::fuzz::{self, args::FuzzArgs};
use crate::test_runner::mutate::{self, args::MutateArgs};

/// Parsed top-level `finch` subcommand.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    New(NewArgs),
    Init(InitArgs),
    Check(CheckArgs),
    Build(BuildArgs),
    Run(RunArgs),
    Interpret(finchc::interpret::InterpretArgs),
    Test(TestArgs),
    Fuzz(FuzzArgs),
    Mutate(MutateArgs),
    Doctest(DoctestArgs),
    Fmt(FmtArgs),
    Lint(LintArgs),
    Fetch(FetchArgs),
    Add(AddArgs),
    Update(UpdateArgs),
    Publish(crate::publish::PublishArgs),
    Vendor(crate::vendor::VendorArgs),
    Metadata(crate::metadata::MetadataArgs),
    Tree(TreeArgs),
    Clean(CleanArgs),
    Lsp(LspArgs),
    Version { verbose: bool },
    Help(Option<String>),
}

/// `finch new <path> [--bin | --lib] [--name <name>]`
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewArgs {
    pub path: PathBuf,
    pub kind: TemplateKind,
    pub name: Option<String>,
}

/// `finch init [path] [--bin | --lib] [--name <name>]`
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InitArgs {
    pub path: Option<PathBuf>,
    pub kind: TemplateKind,
    pub name: Option<String>,
}

/// `finch check [-p <pkg>] [--workspace] [--release] [--target <name>] [--manifest-path <path>]`
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CheckArgs {
    /// Use only repositories that are on this machine already.
    pub offline: bool,
    pub package: Option<String>,
    pub workspace: bool,
    pub release: bool,
    pub target: Option<String>,
    pub manifest_path: Option<PathBuf>,
    pub verbose: bool,
}

/// `finch build [-p <pkg>] [--workspace] [--bin <name>] [--bins] [--lib] [--release] [--target <name>] [--manifest-path <path>] [-v|--verbose]`
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BuildArgs {
    /// Use only repositories that are on this machine already.
    pub offline: bool,
    pub package: Option<String>,
    pub workspace: bool,
    pub bin: Option<String>,
    pub bins: bool,
    pub lib: bool,
    pub release: bool,
    pub target: Option<String>,
    pub manifest_path: Option<PathBuf>,
    pub runtime_lib: Option<PathBuf>,
    pub verbose: bool,
}

/// `finch run [-p <pkg>] [--bin <name>] [--release] [--target <name>] [--manifest-path <path>] [-- <args...>]`
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RunArgs {
    /// Use only repositories that are on this machine already.
    pub offline: bool,
    pub package: Option<String>,
    pub bin: Option<String>,
    pub release: bool,
    pub target: Option<String>,
    pub manifest_path: Option<PathBuf>,
    pub runtime_lib: Option<PathBuf>,
    pub verbose: bool,
    pub app_args: Vec<String>,
}

/// `finch test [-p <pkg>] [--workspace] [--lib] [--test <name>] [--jobs <count>] [--repeat <count>] [--tries <count>] [--seed <number>] [--deny-skips] [--release] [--target <name>] [--manifest-path <path>] [names...]`
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TestArgs {
    /// Use only repositories that are on this machine already.
    pub offline: bool,
    pub run: RunOptions,
    pub package: Option<String>,
    pub workspace: bool,
    pub lib: bool,
    pub test: Option<String>,
    pub release: bool,
    pub target: Option<String>,
    pub manifest_path: Option<PathBuf>,
    pub runtime_lib: Option<PathBuf>,
    pub verbose: bool,
    /// Parts of the names of the tests to run, or none for all of them.
    pub filters: Vec<String>,
    /// Show which code no test reaches.
    pub coverage: bool,
    /// Only on the lines that differ from this branch.
    pub changed: Option<String>,
    /// Fail if there is such code.
    pub deny_untested: bool,
    /// Also write an LCOV file.
    pub lcov: Option<PathBuf>,
}

/// `finch fmt [--check] [-p <pkg>] [--workspace] [--manifest-path <path>] [paths...]`
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FmtArgs {
    pub check: bool,
    pub package: Option<String>,
    pub workspace: bool,
    pub manifest_path: Option<PathBuf>,
    pub verbose: bool,
    pub paths: Vec<PathBuf>,
}

/// `finch lint [--manifest-path <path>] [--deny-warnings | -D warnings] [--allow <code_or_name>] [target_path]`
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LintArgs {
    /// Use only repositories that are on this machine already.
    pub offline: bool,
    pub list: bool,
    pub extended: bool,
    pub fix: bool,
    pub dry_run: bool,
    pub manifest_path: Option<PathBuf>,
    pub deny_warnings: bool,
    pub allow: Vec<String>,
    pub package: Option<String>,
    pub workspace: bool,
    pub target: Option<String>,
    pub target_path: Option<PathBuf>,
}

/// `finch tree [-p <pkg>] [--manifest-path <path>]`
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TreeArgs {
    /// Use only repositories that are on this machine already.
    pub offline: bool,
    pub package: Option<String>,
    pub manifest_path: Option<PathBuf>,
}

/// `finch fetch [--manifest-path <path>]`
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FetchArgs {
    pub manifest_path: Option<PathBuf>,
}

/// `finch clean [--manifest-path <path>]`
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CleanArgs {
    pub manifest_path: Option<PathBuf>,
    pub verbose: bool,
}

/// `finch lsp [args...]`
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LspArgs {
    pub forward_args: Vec<String>,
}

/// Errors returned while parsing `finch` CLI arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CliError {
    UnknownCommand(String),
    UnknownFlag {
        subcommand: &'static str,
        flag: String,
    },
    MissingValue {
        subcommand: &'static str,
        flag: String,
    },
    InvalidValue {
        subcommand: &'static str,
        flag: &'static str,
        expected: &'static str,
    },
    MissingPositional {
        subcommand: &'static str,
        arg: &'static str,
    },
    UnexpectedPositional {
        subcommand: &'static str,
        value: String,
    },
    ConflictingFlags {
        subcommand: &'static str,
        detail: &'static str,
    },
}

impl fmt::Display for CliError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownCommand(cmd) => {
                write!(f, "unknown subcommand `{cmd}` (run `finch help` for usage)")
            }
            Self::UnknownFlag { subcommand, flag } => {
                write!(f, "unknown option `{flag}` for `finch {subcommand}`")
            }
            Self::MissingValue { subcommand, flag } => {
                write!(
                    f,
                    "option `{flag}` for `finch {subcommand}` requires a value"
                )
            }
            Self::InvalidValue {
                subcommand,
                flag,
                expected,
            } => {
                write!(
                    f,
                    "option `{flag}` for `finch {subcommand}` expects {expected}"
                )
            }
            Self::MissingPositional { subcommand, arg } => {
                write!(
                    f,
                    "missing required argument `<{arg}>` for `finch {subcommand}`"
                )
            }
            Self::UnexpectedPositional { subcommand, value } => {
                write!(
                    f,
                    "unexpected positional argument `{value}` for `finch {subcommand}`"
                )?;
                if *subcommand == "interpret" {
                    f.write_str(", pass program arguments after `--`")?;
                }
                Ok(())
            }
            Self::ConflictingFlags { subcommand, detail } => {
                write!(f, "conflicting options for `finch {subcommand}`: {detail}")
            }
        }
    }
}

impl std::error::Error for CliError {}

/// Parses CLI arguments (excluding argv[0]) into a [`Command`].
pub fn parse_args<I, S>(args: I) -> Result<Command, CliError>
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    let items: Vec<String> = args.into_iter().map(Into::into).collect();
    let Some(first) = items.first() else {
        return Ok(Command::Help(None));
    };

    let rest = &items[1..];
    match first.as_str() {
        "-h" | "--help" => Ok(Command::Help(None)),
        "help" => Ok(Command::Help(rest.first().cloned())),
        "-V" | "--version" | "version" => Ok(Command::Version {
            verbose: rest.iter().any(|arg| arg == "-v" || arg == "--verbose"),
        }),
        "new" => finish("new", parse_new(rest), Command::New),
        "init" => finish("init", parse_init(rest), Command::Init),
        "check" => finish("check", parse_check(rest), Command::Check),
        "build" => finish("build", parse_build(rest), Command::Build),
        "run" => finish("run", parse_run(rest), Command::Run),
        "interpret" => finish(
            "interpret",
            finchc::interpret::parse(rest),
            Command::Interpret,
        ),
        "test" => finish("test", parse_test(rest), Command::Test),
        "fuzz" => finish("fuzz", fuzz::args::parse(rest), Command::Fuzz),
        "mutate" => finish("mutate", mutate::args::parse(rest), Command::Mutate),
        "doctest" => finish("doctest", DoctestArgs::parse(rest), Command::Doctest),
        "fmt" => finish("fmt", parse_fmt(rest), Command::Fmt),
        "lint" => finish("lint", parse_lint(rest), Command::Lint),
        "metadata" => finish("metadata", crate::metadata::parse(rest), Command::Metadata),
        "add" => finish("add", parse_add(rest), Command::Add),
        "update" => finish("update", parse_update(rest), Command::Update),
        "fetch" => finish("fetch", parse_fetch(rest), Command::Fetch),
        "publish" => finish("publish", parse_publish(rest), Command::Publish),
        "vendor" => finish("vendor", parse_vendor(rest), Command::Vendor),
        "tree" => finish("tree", parse_tree(rest), Command::Tree),
        "clean" => finish("clean", parse_clean(rest), Command::Clean),
        "lsp" => Ok(Command::Lsp(LspArgs {
            forward_args: rest.to_vec(),
        })),
        other => Err(CliError::UnknownCommand(other.to_string())),
    }
}

/// Renders help text for `finch` or an individual subcommand.
pub fn render_help(topic: Option<&str>) -> String {
    let help = match topic {
        Some("new") => "Usage: finch new <path> [--bin | --lib] [--name <name>]\n\nCreate a new Finch package in a new directory.\n".to_string(),
        Some("init") => "Usage: finch init [path] [--bin | --lib] [--name <name>]\n\nInitialize a Finch package in an existing directory.\n".to_string(),
        Some("check") => "Usage: finch check [-p <pkg>] [--workspace] [--release] [--target <name>] [--offline] [--manifest-path <path>]\n\nType-check Finch packages and workspace members without linking.\n".to_string(),
        Some("build") => "Usage: finch build [-p <pkg>] [--workspace] [--bin <name>] [--bins] [--lib] [--release] [--target <name>] [--offline] [--manifest-path <path>] [-v|--verbose]\n\nCompile shared Finch libraries (`deps/lib<pkg>.a` + `.meta`) and executables (`target/{debug,release}/<bin>`).\n".to_string(),
        Some("run") => "Usage: finch run [-p <pkg>] [--bin <name>] [--release] [--target <name>] [--offline] [--manifest-path <path>] [-- <args...>]\n\nBuild and execute a Finch binary target.\n".to_string(),
        Some("test") => "Usage: finch test [-p <pkg>] [--workspace] [--target <name>] [--lib] [--test <name>] [--jobs <count>] [--repeat <count>] [--tries <count>] [--seed <number>] [--deny-skips] [--coverage [--changed <branch>] [--deny-untested] [--lcov <path>]] [--release] [--offline] [--manifest-path <path>] [-v|--verbose] [names...]\n\nCompile and execute scoped unit (`src/**/*.finch`) and integration (`tests/*.finch`) `@Test` suites. Give parts of names, such as `parses` or `rows[2]`, to run only those tests. A suite that did not change since the last run is not compiled again, and -v names it.\n\nEach test case runs in a process of its own, with a temporary folder of its own and a limit of 60 seconds unless it names another one. Up to one case for each core runs at a time, or as many as --jobs says. With --repeat each case runs that often and fails if one run does. A test that takes a `testing.Draw` runs 1,000 times with other values. They are the same in each run, unless --seed names another number, and --tries makes more or fewer tries. A failure that `finch fuzz` saved in `tests/failures/` runs before its test, and is skipped if the test draws other values by now. A test that skips itself with `testing.skip` counts as a success unless you pass --deny-skips.\n\n  --coverage       After the tests, list the code of the package that none of them came to. Write `// finch-coverage: allow(untested)` above code that needs no test. With -v each file shows its share\n  --changed        Only lines that differ from this branch, committed or not\n  --deny-untested  Exit 1 if the list has an entry\n  --lcov           Also write an LCOV file for an editor or a website\n".to_string(),
        Some("fuzz") => fuzz::args::help(),
        Some("mutate") => mutate::args::help(),
        Some("interpret") => finchc::interpret::help("finch"),
        Some("doctest") => finchc::doctest::command::help("finch"),
        Some("fmt") => "Usage: finch fmt [--check] [-v] [-p <pkg>] [--workspace] [--manifest-path <path>] [paths...]\n\nFormat Finch files in place. Explicit file or directory paths override package discovery.\n  --check        Print a unified diff and exit 1 if any file would change. Writes nothing.\n  -v, --verbose  List the files formatted in place\n".to_string(),
        Some("lint") => "Usage: finch lint [--list] [--extended] [--fix] [--dry-run] [--offline] [--manifest-path <path>] [-p <pkg>] [--workspace] [--target <name>] [--deny-warnings | -D warnings] [--allow <code_or_name>] [target_path]\n\nRun Clippy-style static lint checks after parsing and type-checking.\n  --list      Show all rules, groups and available fixes\n  --extended  Include additional checks for API design\n  --fix       Apply checked edits and report remaining warnings\n  --dry-run   Preview edits without writing (also with --fix)\n".to_string(),
        Some("metadata") => "Usage: finch metadata [--format json] [--release] [--manifest-path <path>]\n\nPrint versioned JSON with workspace members, sources, dependencies and executable paths without building anything.\n".to_string(),
        Some("tree") => "Usage: finch tree [-p <pkg>] [--offline] [--manifest-path <path>]\n\nDisplay the ASCII package dependency graph, marking shared diamond crates with `(*)`.\n".to_string(),
        Some("add") => "Usage: finch add <package>... [--git <address> | --url <address>] [--tag <tag> | --branch <branch> | --rev <commit>] [--name <source>] [--dev] [--manifest-path <path>]\n\nAdd packages from a git repository to `finch.toml`, and fetch them. Without a choice, this is the newest release, which is the highest tag such as `v0.3.1`. A repository without a release gives the newest commit of its main branch.\n  --git     Address of the repository. It can be left out if the project names one already\n  --url     Address of a `.tar.gz` archive, in place of a repository: `https` or `file`. An archive is exact, like a commit\n  --tag     A release such as `v0.3.1`, or any other tag\n  --branch  A branch. `finch.lock` holds its commit until `finch update`\n  --rev     The full hash of a commit\n  --name    Name in `[sources]`. The default is the last part of the address\n  --dev     Add to `[dev-dependencies]`\n".to_string(),
        Some("vendor") => "Usage: finch vendor [--manifest-path <path>]\n\nFetch what `[sources]` names and copy it into `vendor/<sha256>` of the project, one folder for each repository in `finch.lock`. A build reads a copy there before `~/.finch/sources`, so a machine with the project needs no network and no store. Each build checks the copies against `finch.lock`: a changed file stops it. Copies that the lock names no more are removed.\n".to_string(),
        Some("publish") => "Usage: finch publish [--check] [--push] [--manifest-path <path>]\n\nPublish the version in the root `finch.toml` of this repository as a release: the tag `v` plus the version. Nothing is uploaded. The commit must have everything, and it is built, tested and linted in an empty folder, with the files as `finch fetch` writes them for a user.\n  --check  Only the checks. No tag is made\n  --push   Also push the tag to `origin`. A tag that is public is never changed\n".to_string(),
        Some("update") => "Usage: finch update [<source>...] [--tag <tag> | --branch <branch> | --rev <commit>] [--breaking] [--check] [--manifest-path <path>]\n\nChange what `finch.toml` asks of repositories in `[sources]`, and fetch it. Without a name, this is every repository. Without a choice, a release moves to the newest one with the same first number, a branch to its newest commit, and a commit to the newest one of the main branch. A tag that is not a release stays. A release that a package needs is raised with it.\n  --breaking  Also take a release with another first number, which may break the program\n  --check     Only say what would change\n".to_string(),
        Some("fetch") => "Usage: finch fetch [--manifest-path <path>]\n\nDownload the git repositories that `finch.toml` names in `[sources]`, and the Rust crates of all packages and their tests. Write `finch.lock` and `finch-rust.lock`, and commit both. The other commands use only what these files name.\n".to_string(),
        Some("clean") => "Usage: finch clean [--manifest-path <path>]\n\nRemove `target/` and `.finch-cache/` for the workspace or package.\n".to_string(),
        Some("lsp") => "Usage: finch lsp [args...]\n\nLaunch the `finch-lsp` language server forwarding arguments and stdio.\n".to_string(),
        _ => concat!(
            "Finch package manager and build tool\n\n",
            "Usage: finch <command> [options]\n\n",
            "Commands:\n",
            "  new      Create a new Finch package (`--bin` or `--lib`)\n",
            "  init     Initialize a Finch package in an existing directory\n",
            "  check    Type-check packages and workspace members without linking\n",
            "  build    Compile shared Finch crates (`lib<pkg>.a`) and binaries\n",
            "  interpret  Run verified MIR or compare optimizations\n",
            "  run      Build and execute a binary target\n",
            "  test     Run scoped unit and integration `@Test` suites\n",
            "  fuzz     Search for values with which a test fails\n",
            "  mutate   Change the code and tell what no test notices\n",
            "  doctest  Verify (and optionally `--run`) Markdown ` ```finch ` doctests\n",
            "  fmt      Format `.finch` source files (`--check` for CI diffs)\n",
            "  lint     Run static lint checks (`--deny-warnings` for CI gates)\n",
            "  add      Add packages from a git repository\n",
            "  update   Use a newer release or commit of a repository in `[sources]`\n",
            "  publish  Check a library as its users get it, and tag the release\n",
            "  vendor   Copy the repositories in `finch.lock` into `vendor` of the project\n",
            "  fetch    Download packages and Rust crates, and write the lock files\n",
            "  metadata Print workspace, package and target information in JSON\n",
            "  tree     Display the ASCII workspace dependency tree\n",
            "  clean    Remove `target/` and `.finch-cache/` build artifacts\n",
            "  lsp      Start the `finch-lsp` language server\n",
            "  help     Print help for `finch` or a subcommand\n\n",
            "Options:\n",
            "  -V, --version    Print version information (`--verbose` adds the runtime sources)\n",
            "  -h, --help       Print help information\n",
        )
        .to_string(),
    };
    finchc::cli::with_target_help(topic, help)
}

fn finish<T>(
    subcommand: &'static str,
    parsed: Parsed<T>,
    wrap: fn(T) -> Command,
) -> Result<Command, CliError> {
    match parsed {
        Ok(Some(args)) => Ok(wrap(args)),
        Ok(None) => Ok(Command::Help(Some(subcommand.to_string()))),
        Err(err) => Err(match err {
            ArgError::MissingValue(flag) => CliError::MissingValue { subcommand, flag },
            ArgError::MissingArgument(arg) => CliError::MissingPositional { subcommand, arg },
            ArgError::UnknownFlag(flag) => CliError::UnknownFlag { subcommand, flag },
            ArgError::InvalidValue { flag, expected } => CliError::InvalidValue {
                subcommand,
                flag,
                expected,
            },
            ArgError::ExtraPath(value) => CliError::UnexpectedPositional { subcommand, value },
            ArgError::Conflict(detail) => CliError::ConflictingFlags { subcommand, detail },
        }),
    }
}

fn parse_init(args: &[String]) -> Parsed<InitArgs> {
    let mut path = None;
    let mut is_bin = false;
    let mut is_lib = false;
    let mut name = None;
    let mut args = Args::new(args);
    while let Some(arg) = args.advance() {
        match arg {
            "-h" | "--help" => return Ok(None),
            "--bin" => is_bin = true,
            "--lib" => is_lib = true,
            _ if let Some(v) = args.value(&["--name"])? => name = Some(v),
            _ => args.positional(&mut path)?,
        }
    }
    let kind = match (is_bin, is_lib) {
        (true, true) => {
            return Err(ArgError::Conflict(
                "cannot specify both `--bin` and `--lib`",
            ));
        }
        (_, true) => TemplateKind::Lib,
        (_, false) => TemplateKind::Bin,
    };
    Ok(Some(InitArgs { path, kind, name }))
}

fn parse_new(args: &[String]) -> Parsed<NewArgs> {
    let Some(InitArgs { path, kind, name }) = parse_init(args)? else {
        return Ok(None);
    };
    let path = path.ok_or(ArgError::MissingArgument("path"))?;
    Ok(Some(NewArgs { path, kind, name }))
}

fn parse_check(args: &[String]) -> Parsed<CheckArgs> {
    let mut out = CheckArgs::default();
    let mut args = Args::new(args);
    while let Some(arg) = args.advance() {
        match arg {
            "-h" | "--help" => return Ok(None),
            "--offline" => out.offline = true,
            "--workspace" => out.workspace = true,
            "--release" => out.release = true,
            "-v" | "--verbose" => out.verbose = true,
            _ if let Some(v) = args.value(&["-p", "--package"])? => out.package = Some(v),
            _ if let Some(v) = args.value(&["--target"])? => out.target = Some(v),
            _ if let Some(v) = args.value(&["--manifest-path"])? => {
                out.manifest_path = Some(v.into())
            }
            _ => return Err(args.unexpected()),
        }
    }
    Ok(Some(out))
}

fn parse_build(args: &[String]) -> Parsed<BuildArgs> {
    let mut out = BuildArgs::default();
    let mut args = Args::new(args);
    while let Some(arg) = args.advance() {
        match arg {
            "-h" | "--help" => return Ok(None),
            "--offline" => out.offline = true,
            "--workspace" => out.workspace = true,
            "--bins" => out.bins = true,
            "--lib" => out.lib = true,
            "--release" => out.release = true,
            "-v" | "--verbose" => out.verbose = true,
            _ if let Some(v) = args.value(&["-p", "--package"])? => out.package = Some(v),
            _ if let Some(v) = args.value(&["--bin"])? => out.bin = Some(v),
            _ if let Some(v) = args.value(&["--target"])? => out.target = Some(v),
            _ if let Some(v) = args.value(&["--manifest-path"])? => {
                out.manifest_path = Some(v.into())
            }
            _ if let Some(v) = args.value(&["--runtime-lib"])? => out.runtime_lib = Some(v.into()),
            _ => return Err(args.unexpected()),
        }
    }
    if out.lib && (out.bins || out.bin.is_some()) {
        return Err(ArgError::Conflict(
            "cannot combine `--lib` with `--bin` or `--bins`",
        ));
    }
    Ok(Some(out))
}

fn parse_run(args: &[String]) -> Parsed<RunArgs> {
    let mut out = RunArgs::default();
    let mut args = Args::new(args);
    while let Some(arg) = args.advance() {
        match arg {
            "-h" | "--help" => return Ok(None),
            "--offline" => out.offline = true,
            "--" => out.app_args = args.remaining(),
            "--release" => out.release = true,
            "-v" | "--verbose" => out.verbose = true,
            _ if let Some(v) = args.value(&["-p", "--package"])? => out.package = Some(v),
            _ if let Some(v) = args.value(&["--bin"])? => out.bin = Some(v),
            _ if let Some(v) = args.value(&["--target"])? => out.target = Some(v),
            _ if let Some(v) = args.value(&["--manifest-path"])? => {
                out.manifest_path = Some(v.into())
            }
            _ if let Some(v) = args.value(&["--runtime-lib"])? => out.runtime_lib = Some(v.into()),
            _ => return Err(args.unexpected()),
        }
    }
    Ok(Some(out))
}

fn parse_test(args: &[String]) -> Parsed<TestArgs> {
    let mut out = TestArgs::default();
    let mut args = Args::new(args);
    while let Some(arg) = args.advance() {
        match arg {
            "-h" | "--help" => return Ok(None),
            "--offline" => out.offline = true,
            "--workspace" => out.workspace = true,
            "--lib" => out.lib = true,
            "--release" => out.release = true,
            "--coverage" => out.coverage = true,
            "--deny-untested" => out.deny_untested = true,
            "-v" | "--verbose" => out.verbose = true,
            _ if args.test_run(&mut out.run)? => {}
            _ if let Some(v) = args.value(&["-p", "--package"])? => out.package = Some(v),
            _ if let Some(v) = args.value(&["--lcov"])? => out.lcov = Some(v.into()),
            _ if let Some(v) = args.value(&["--changed"])? => out.changed = Some(v),
            _ if let Some(v) = args.value(&["--test"])? => out.test = Some(v),
            _ if let Some(v) = args.value(&["--filter"])? => out.filters.push(v),
            _ if let Some(v) = args.value(&["--target"])? => out.target = Some(v),
            _ if let Some(v) = args.value(&["--manifest-path"])? => {
                out.manifest_path = Some(v.into())
            }
            _ if let Some(v) = args.value(&["--runtime-lib"])? => out.runtime_lib = Some(v.into()),
            _ if !arg.starts_with('-') => out.filters.push(arg.to_owned()),
            _ => return Err(args.unexpected()),
        }
    }
    if !out.coverage {
        // Without the list these would do nothing, and nobody would see that.
        if out.changed.is_some() {
            return Err(ArgError::Conflict("`--changed` needs `--coverage`"));
        }
        if out.lcov.is_some() {
            return Err(ArgError::Conflict("`--lcov` needs `--coverage`"));
        }
        if out.deny_untested {
            return Err(ArgError::Conflict("`--deny-untested` needs `--coverage`"));
        }
    }
    if out.lib && out.test.is_some() {
        return Err(ArgError::Conflict(
            "cannot combine `--lib` and `--test <name>`",
        ));
    }
    Ok(Some(out))
}

fn parse_fmt(args: &[String]) -> Parsed<FmtArgs> {
    let mut out = FmtArgs::default();
    let mut args = Args::new(args);
    while let Some(arg) = args.advance() {
        match arg {
            "-h" | "--help" => return Ok(None),
            "--check" => out.check = true,
            "--workspace" => out.workspace = true,
            "-v" | "--verbose" => out.verbose = true,
            _ if let Some(v) = args.value(&["-p", "--package"])? => out.package = Some(v),
            _ if let Some(v) = args.value(&["--manifest-path"])? => {
                out.manifest_path = Some(v.into())
            }
            _ if arg.starts_with('-') => return Err(args.unexpected()),
            _ => out.paths.push(arg.into()),
        }
    }
    Ok(Some(out))
}

fn parse_lint(args: &[String]) -> Parsed<LintArgs> {
    let mut out = LintArgs::default();
    let mut args = Args::new(args);
    while let Some(arg) = args.advance() {
        match arg {
            "-h" | "--help" => return Ok(None),
            "--offline" => out.offline = true,
            "--fix" => out.fix = true,
            "--dry-run" => out.dry_run = true,
            "--list" => out.list = true,
            "--extended" => out.extended = true,
            "--workspace" => out.workspace = true,
            _ if args.denies_warnings()? => out.deny_warnings = true,
            _ if let Some(v) = args.value(&["--allow"])? => out.allow.push(v),
            _ if let Some(v) = args.value(&["-p", "--package"])? => out.package = Some(v),
            _ if let Some(v) = args.value(&["--target"])? => out.target = Some(v),
            _ if let Some(v) = args.value(&["--manifest-path"])? => {
                out.manifest_path = Some(v.into())
            }
            _ => args.positional(&mut out.target_path)?,
        }
    }
    Ok(Some(out))
}

fn parse_tree(args: &[String]) -> Parsed<TreeArgs> {
    let mut out = TreeArgs::default();
    let mut args = Args::new(args);
    while let Some(arg) = args.advance() {
        match arg {
            "-h" | "--help" => return Ok(None),
            "--offline" => out.offline = true,
            _ if let Some(v) = args.value(&["-p", "--package"])? => out.package = Some(v),
            _ if let Some(v) = args.value(&["--manifest-path"])? => {
                out.manifest_path = Some(v.into())
            }
            _ => return Err(args.unexpected()),
        }
    }
    Ok(Some(out))
}

/// `--tag`, `--branch` or `--rev`, of which there can be one.
fn parse_pick(args: &mut Args<'_>, pick: &mut Pick) -> Result<bool, ArgError> {
    type Kind = fn(String) -> Pick;
    let kinds: [(_, Kind); 3] = [
        ("--tag", Pick::Tag),
        ("--branch", Pick::Branch),
        ("--rev", Pick::Rev),
    ];
    for (flag, kind) in kinds {
        if let Some(value) = args.value(&[flag])? {
            if *pick != Pick::Newest {
                return Err(ArgError::Conflict(
                    "use one of `--tag`, `--branch` and `--rev`",
                ));
            }
            *pick = kind(value);
            return Ok(true);
        }
    }
    Ok(false)
}

fn parse_add(args: &[String]) -> Parsed<AddArgs> {
    let mut out = AddArgs::default();
    let mut args = Args::new(args);
    while let Some(arg) = args.advance() {
        match arg {
            "-h" | "--help" => return Ok(None),
            "--dev" => out.dev = true,
            _ if parse_pick(&mut args, &mut out.pick)? => {}
            _ if let Some(v) = args.value(&["--git"])? => out.git = Some(v),
            _ if let Some(v) = args.value(&["--url"])? => out.url = Some(v),
            _ if let Some(v) = args.value(&["--name"])? => out.name = Some(v),
            _ if let Some(v) = args.value(&["--manifest-path"])? => {
                out.manifest_path = Some(v.into())
            }
            _ if arg.starts_with('-') => return Err(args.unexpected()),
            _ => out.packages.push(arg.to_owned()),
        }
    }
    if out.packages.is_empty() {
        return Err(ArgError::MissingArgument("package"));
    }
    Ok(Some(out))
}

fn parse_update(args: &[String]) -> Parsed<UpdateArgs> {
    let mut out = UpdateArgs::default();
    let mut args = Args::new(args);
    while let Some(arg) = args.advance() {
        match arg {
            "-h" | "--help" => return Ok(None),
            "--breaking" => out.breaking = true,
            "--check" => out.check = true,
            _ if parse_pick(&mut args, &mut out.pick)? => {}
            _ if let Some(v) = args.value(&["--manifest-path"])? => {
                out.manifest_path = Some(v.into())
            }
            _ if arg.starts_with('-') => return Err(args.unexpected()),
            _ => out.sources.push(arg.to_owned()),
        }
    }
    Ok(Some(out))
}

fn parse_vendor(args: &[String]) -> Parsed<crate::vendor::VendorArgs> {
    let mut out = crate::vendor::VendorArgs::default();
    let mut args = Args::new(args);
    while let Some(arg) = args.advance() {
        match arg {
            "-h" | "--help" => return Ok(None),
            _ if let Some(v) = args.value(&["--manifest-path"])? => {
                out.manifest_path = Some(v.into())
            }
            _ => return Err(args.unexpected()),
        }
    }
    Ok(Some(out))
}

fn parse_publish(args: &[String]) -> Parsed<crate::publish::PublishArgs> {
    let mut out = crate::publish::PublishArgs::default();
    let mut args = Args::new(args);
    while let Some(arg) = args.advance() {
        match arg {
            "-h" | "--help" => return Ok(None),
            "--check" => out.check = true,
            "--push" => out.push = true,
            _ if let Some(v) = args.value(&["--manifest-path"])? => {
                out.manifest_path = Some(v.into())
            }
            _ => return Err(args.unexpected()),
        }
    }
    if out.check && out.push {
        return Err(ArgError::Conflict(
            "`--check` makes no tag, so `--push` has nothing to push",
        ));
    }
    Ok(Some(out))
}

fn parse_fetch(args: &[String]) -> Parsed<FetchArgs> {
    let mut out = FetchArgs::default();
    let mut args = Args::new(args);
    while let Some(arg) = args.advance() {
        match arg {
            "-h" | "--help" => return Ok(None),
            _ if let Some(v) = args.value(&["--manifest-path"])? => {
                out.manifest_path = Some(v.into())
            }
            _ => return Err(args.unexpected()),
        }
    }
    Ok(Some(out))
}

fn parse_clean(args: &[String]) -> Parsed<CleanArgs> {
    let mut out = CleanArgs::default();
    let mut args = Args::new(args);
    while let Some(arg) = args.advance() {
        match arg {
            "-h" | "--help" => return Ok(None),
            "-v" | "--verbose" => out.verbose = true,
            _ if let Some(v) = args.value(&["--manifest-path"])? => {
                out.manifest_path = Some(v.into())
            }
            _ => return Err(args.unexpected()),
        }
    }
    Ok(Some(out))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn parses_doctest_mdbook_preprocessor_flags() {
        assert_eq!(
            parse_args(["doctest", "--mdbook-preprocessor"]).unwrap(),
            Command::Doctest(DoctestArgs {
                mdbook_preprocessor: true,
                ..DoctestArgs::default()
            })
        );
        assert_eq!(
            parse_args(["doctest", "--mdbook-preprocessor", "supports", "html"]).unwrap(),
            Command::Doctest(DoctestArgs {
                mdbook_preprocessor: true,
                mdbook_supports_renderer: Some("html".to_string()),
                ..DoctestArgs::default()
            })
        );
        assert!(parse_args(["doctest", "--mdbook-preprocessor", "supports"]).is_err());
    }

    #[test]
    fn a_value_of_the_wrong_kind_names_the_option_and_what_it_expects() {
        let message = |args: &[&str]| parse_args(args.iter().copied()).unwrap_err().to_string();
        assert_eq!(
            message(&["test", "--jobs", "many"]),
            "option `--jobs` for `finch test` expects a positive integer"
        );
        assert_eq!(
            message(&["interpret", "--steps", "none"]),
            "option `--steps` for `finch interpret` expects a positive integer"
        );
        assert_eq!(
            message(&["metadata", "--format", "yaml"]),
            "option `--format` for `finch metadata` expects `json`"
        );
        assert_eq!(
            message(&["test", "--repeat", "0"]),
            "option `--repeat` for `finch test` expects a positive integer"
        );
    }

    #[test]
    fn interpret_reports_its_arguments_as_the_other_commands_do() {
        let message = |args: &[&str]| parse_args(args.iter().copied()).unwrap_err().to_string();
        assert_eq!(
            message(&["interpret", "--fast"]),
            "unknown option `--fast` for `finch interpret`"
        );
        assert_eq!(
            message(&["interpret", "a.finch", "b.finch"]),
            "unexpected positional argument `b.finch` for `finch interpret`, \
             pass program arguments after `--`"
        );
        assert_eq!(
            parse_args(["interpret", "-h"]).unwrap(),
            Command::Help(Some("interpret".to_string()))
        );
    }
}
