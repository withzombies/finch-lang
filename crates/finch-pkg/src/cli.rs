//! Command-line argument parser and help text for the Cargo-style `finch` CLI.

use core::fmt;
use std::path::PathBuf;

use crate::scaffold::TemplateKind;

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
    Doctest(DoctestArgs),
    Fmt(FmtArgs),
    Lint(LintArgs),
    Metadata(crate::metadata::MetadataArgs),
    Tree(TreeArgs),
    Clean(CleanArgs),
    Lsp(LspArgs),
    Version,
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
    pub package: Option<String>,
    pub bin: Option<String>,
    pub release: bool,
    pub target: Option<String>,
    pub manifest_path: Option<PathBuf>,
    pub runtime_lib: Option<PathBuf>,
    pub verbose: bool,
    pub app_args: Vec<String>,
}

/// `finch test [-p <pkg>] [--workspace] [--lib] [--test <name>] [--serial | --jobs <count>] [--release] [--target <name>] [--manifest-path <path>] [filter]`
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TestArgs {
    pub workers: Option<usize>,
    pub package: Option<String>,
    pub workspace: bool,
    pub lib: bool,
    pub test: Option<String>,
    pub release: bool,
    pub target: Option<String>,
    pub manifest_path: Option<PathBuf>,
    pub runtime_lib: Option<PathBuf>,
    pub verbose: bool,
    pub filter: Option<String>,
}

/// `finch doctest [<path>] [--run] [--deny-warnings] [--release] [--target <name>] [--runtime-lib <path>] [--filter <substr>] [--mdbook-preprocessor [supports <renderer>]]`
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DoctestArgs {
    pub path: Option<PathBuf>,
    pub run: bool,
    pub deny_warnings: bool,
    pub release: bool,
    pub target: Option<String>,
    pub runtime_lib: Option<PathBuf>,
    pub filter: Option<String>,
    pub mdbook_preprocessor: bool,
    pub mdbook_supports_renderer: Option<String>,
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
    pub package: Option<String>,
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
    InvalidMetadataFormat(String),
    Interpret(String),
    UnknownFlag {
        subcommand: &'static str,
        flag: String,
    },
    MissingValue {
        subcommand: &'static str,
        flag: String,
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
            Self::Interpret(msg) => f.write_str(msg),
            Self::InvalidMetadataFormat(format) => write!(
                f,
                "unsupported metadata format `{format}`. Use `--format json`"
            ),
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
                )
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
        "-V" | "--version" | "version" => Ok(Command::Version),
        "new" => parse_new(rest),
        "init" => parse_init(rest),
        "check" => parse_check(rest),
        "build" => parse_build(rest),
        "run" => parse_run(rest),
        "interpret" => Ok(finchc::interpret::parse(rest)
            .map_err(CliError::Interpret)?
            .map_or_else(
                || Command::Help(Some("interpret".into())),
                Command::Interpret,
            )),
        "test" => parse_test(rest),
        "doctest" => parse_doctest(rest),
        "fmt" => parse_fmt(rest),
        "lint" => parse_lint(rest),
        "metadata" => crate::metadata::parse(rest),
        "tree" => parse_tree(rest),
        "clean" => parse_clean(rest),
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
        Some("check") => "Usage: finch check [-p <pkg>] [--workspace] [--release] [--target <name>] [--manifest-path <path>]\n\nType-check Finch packages and workspace members without linking.\n".to_string(),
        Some("build") => "Usage: finch build [-p <pkg>] [--workspace] [--bin <name>] [--bins] [--lib] [--release] [--target <name>] [--manifest-path <path>] [-v|--verbose]\n\nCompile shared Finch libraries (`deps/lib<pkg>.a` + `.meta`) and executables (`target/{debug,release}/<bin>`).\n".to_string(),
        Some("run") => "Usage: finch run [-p <pkg>] [--bin <name>] [--release] [--target <name>] [--manifest-path <path>] [-- <args...>]\n\nBuild and execute a Finch binary target.\n".to_string(),
        Some("test") => "Usage: finch test [-p <pkg>] [--workspace] [--target <name>] [--lib] [--test <name>] [--serial | --jobs <count>] [--release] [--manifest-path <path>] [filter]\n\nCompile and execute scoped unit (`src/**/*.finch`) and integration (`tests/*.finch`) `@Test` suites. Filter by function or indexed case name. The default is serial in one process. Use --jobs to isolate cases.\n".to_string(),
        Some("interpret") => finchc::interpret::help("finch"),
        Some("doctest") => "Usage: finch doctest [<path>] [--run] [--deny-warnings] [--release] [--target <name>] [--runtime-lib <path>] [--filter <substr>] [--mdbook-preprocessor [supports <renderer>]]\n\nExtract, lint and verify Markdown ` ```finch ` doctests (optionally executing them with `--run`, or running as an mdBook custom preprocessor with `--mdbook-preprocessor`). Use `--deny-warnings` to fail doctests with lint warnings.\n".to_string(),
        Some("fmt") => "Usage: finch fmt [--check] [-v] [-p <pkg>] [--workspace] [--manifest-path <path>] [paths...]\n\nFormat Finch files in place. Explicit file or directory paths override package discovery.\n  --check        Print a unified diff and exit 1 if any file would change. Writes nothing.\n  -v, --verbose  List the files formatted in place\n".to_string(),
        Some("lint") => "Usage: finch lint [--list] [--extended] [--fix] [--dry-run] [--manifest-path <path>] [-p <pkg>] [--workspace] [--target <name>] [--deny-warnings | -D warnings] [--allow <code_or_name>] [target_path]\n\nRun Clippy-style static lint checks after parsing and type-checking.\n  --list      Show all rules, groups and available fixes\n  --extended  Include additional checks for API design\n  --fix       Apply checked edits and report remaining warnings\n  --dry-run   Preview edits without writing (also with --fix)\n".to_string(),
        Some("metadata") => "Usage: finch metadata [--format json] [--release] [--manifest-path <path>]\n\nPrint versioned JSON with workspace members, sources, dependencies and executable paths without building anything.\n".to_string(),
        Some("tree") => "Usage: finch tree [-p <pkg>] [--manifest-path <path>]\n\nDisplay the ASCII package dependency graph, marking shared diamond crates with `(*)`.\n".to_string(),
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
            "  doctest  Verify (and optionally `--run`) Markdown ` ```finch ` doctests\n",
            "  fmt      Format `.finch` source files (`--check` for CI diffs)\n",
            "  lint     Run static lint checks (`--deny-warnings` for CI gates)\n",
            "  metadata Print workspace, package and target information in JSON\n",
            "  tree     Display the ASCII workspace dependency tree\n",
            "  clean    Remove `target/` and `.finch-cache/` build artifacts\n",
            "  lsp      Start the `finch-lsp` language server\n",
            "  help     Print help for `finch` or a subcommand\n\n",
            "Options:\n",
            "  -V, --version    Print version information\n",
            "  -h, --help       Print help information\n",
        )
        .to_string(),
    };
    finchc::cli::with_target_help(topic, help)
}

fn parse_new(args: &[String]) -> Result<Command, CliError> {
    let mut path: Option<PathBuf> = None;
    let mut is_bin = false;
    let mut is_lib = false;
    let mut name: Option<String> = None;
    let mut i = 0;

    while let Some(arg) = args.get(i) {
        match arg.as_str() {
            "-h" | "--help" => return Ok(Command::Help(Some("new".to_string()))),
            "--bin" => is_bin = true,
            "--lib" => is_lib = true,
            "--name" => {
                i += 1;
                name = Some(take_value(args, i, "new", "--name")?);
            }
            _ => {
                if let Some(val) = arg.strip_prefix("--name=") {
                    name = Some(val.to_string());
                } else if arg.starts_with('-') {
                    return Err(CliError::UnknownFlag {
                        subcommand: "new",
                        flag: arg.clone(),
                    });
                } else if path.is_none() {
                    path = Some(PathBuf::from(arg));
                } else {
                    return Err(CliError::UnexpectedPositional {
                        subcommand: "new",
                        value: arg.clone(),
                    });
                }
            }
        }
        i += 1;
    }

    if is_bin && is_lib {
        return Err(CliError::ConflictingFlags {
            subcommand: "new",
            detail: "cannot specify both `--bin` and `--lib`",
        });
    }
    let Some(path) = path else {
        return Err(CliError::MissingPositional {
            subcommand: "new",
            arg: "path",
        });
    };
    let kind = if is_lib {
        TemplateKind::Lib
    } else {
        TemplateKind::Bin
    };
    Ok(Command::New(NewArgs { path, kind, name }))
}

fn parse_init(args: &[String]) -> Result<Command, CliError> {
    let mut path: Option<PathBuf> = None;
    let mut is_bin = false;
    let mut is_lib = false;
    let mut name: Option<String> = None;
    let mut i = 0;

    while let Some(arg) = args.get(i) {
        match arg.as_str() {
            "-h" | "--help" => return Ok(Command::Help(Some("init".to_string()))),
            "--bin" => is_bin = true,
            "--lib" => is_lib = true,
            "--name" => {
                i += 1;
                name = Some(take_value(args, i, "init", "--name")?);
            }
            _ => {
                if let Some(val) = arg.strip_prefix("--name=") {
                    name = Some(val.to_string());
                } else if arg.starts_with('-') {
                    return Err(CliError::UnknownFlag {
                        subcommand: "init",
                        flag: arg.clone(),
                    });
                } else if path.is_none() {
                    path = Some(PathBuf::from(arg));
                } else {
                    return Err(CliError::UnexpectedPositional {
                        subcommand: "init",
                        value: arg.clone(),
                    });
                }
            }
        }
        i += 1;
    }

    if is_bin && is_lib {
        return Err(CliError::ConflictingFlags {
            subcommand: "init",
            detail: "cannot specify both `--bin` and `--lib`",
        });
    }
    let kind = if is_lib {
        TemplateKind::Lib
    } else {
        TemplateKind::Bin
    };
    Ok(Command::Init(InitArgs { path, kind, name }))
}

fn parse_check(args: &[String]) -> Result<Command, CliError> {
    let mut out = CheckArgs::default();
    let mut i = 0;
    while let Some(arg) = args.get(i) {
        match arg.as_str() {
            "-h" | "--help" => return Ok(Command::Help(Some("check".to_string()))),
            "-p" | "--package" => {
                i += 1;
                out.package = Some(take_value(args, i, "check", arg)?);
            }
            "--workspace" => out.workspace = true,
            "--release" => out.release = true,
            "-v" | "--verbose" => out.verbose = true,
            "--target" => {
                i += 1;
                out.target = Some(take_value(args, i, "check", "--target")?);
            }
            "--manifest-path" => {
                i += 1;
                out.manifest_path = Some(PathBuf::from(take_value(
                    args,
                    i,
                    "check",
                    "--manifest-path",
                )?));
            }
            _ => {
                if let Some(val) = split_eq_flag(arg, &["-p=", "--package="]) {
                    out.package = Some(val.to_string());
                } else if let Some(val) = arg.strip_prefix("--target=") {
                    out.target = Some(val.to_string());
                } else if let Some(val) = arg.strip_prefix("--manifest-path=") {
                    out.manifest_path = Some(PathBuf::from(val));
                } else if arg.starts_with('-') {
                    return Err(CliError::UnknownFlag {
                        subcommand: "check",
                        flag: arg.clone(),
                    });
                } else {
                    return Err(CliError::UnexpectedPositional {
                        subcommand: "check",
                        value: arg.clone(),
                    });
                }
            }
        }
        i += 1;
    }
    Ok(Command::Check(out))
}

fn parse_build(args: &[String]) -> Result<Command, CliError> {
    let mut out = BuildArgs::default();
    let mut i = 0;
    while let Some(arg) = args.get(i) {
        match arg.as_str() {
            "-h" | "--help" => return Ok(Command::Help(Some("build".to_string()))),
            "-p" | "--package" => {
                i += 1;
                out.package = Some(take_value(args, i, "build", arg)?);
            }
            "--workspace" => out.workspace = true,
            "--bin" => {
                i += 1;
                out.bin = Some(take_value(args, i, "build", "--bin")?);
            }
            "--bins" => out.bins = true,
            "--lib" => out.lib = true,
            "--release" => out.release = true,
            "-v" | "--verbose" => out.verbose = true,
            "--target" => {
                i += 1;
                out.target = Some(take_value(args, i, "build", "--target")?);
            }
            "--manifest-path" => {
                i += 1;
                out.manifest_path = Some(PathBuf::from(take_value(
                    args,
                    i,
                    "build",
                    "--manifest-path",
                )?));
            }
            "--runtime-lib" => {
                i += 1;
                out.runtime_lib = Some(PathBuf::from(take_value(
                    args,
                    i,
                    "build",
                    "--runtime-lib",
                )?));
            }
            _ => {
                if let Some(val) = split_eq_flag(arg, &["-p=", "--package="]) {
                    out.package = Some(val.to_string());
                } else if let Some(val) = arg.strip_prefix("--bin=") {
                    out.bin = Some(val.to_string());
                } else if let Some(val) = arg.strip_prefix("--target=") {
                    out.target = Some(val.to_string());
                } else if let Some(val) = arg.strip_prefix("--manifest-path=") {
                    out.manifest_path = Some(PathBuf::from(val));
                } else if let Some(val) = arg.strip_prefix("--runtime-lib=") {
                    out.runtime_lib = Some(PathBuf::from(val));
                } else if arg.starts_with('-') {
                    return Err(CliError::UnknownFlag {
                        subcommand: "build",
                        flag: arg.clone(),
                    });
                } else {
                    return Err(CliError::UnexpectedPositional {
                        subcommand: "build",
                        value: arg.clone(),
                    });
                }
            }
        }
        i += 1;
    }
    if out.lib && (out.bins || out.bin.is_some()) {
        return Err(CliError::ConflictingFlags {
            subcommand: "build",
            detail: "cannot combine `--lib` with `--bin` or `--bins`",
        });
    }
    Ok(Command::Build(out))
}

fn parse_run(args: &[String]) -> Result<Command, CliError> {
    let mut out = RunArgs::default();
    let mut i = 0;
    while let Some(arg) = args.get(i) {
        if arg == "--" {
            if let Some(rest) = args.get(i + 1..) {
                out.app_args.extend(rest.iter().cloned());
            }
            break;
        }
        match arg.as_str() {
            "-h" | "--help" => return Ok(Command::Help(Some("run".to_string()))),
            "-p" | "--package" => {
                i += 1;
                out.package = Some(take_value(args, i, "run", arg)?);
            }
            "--bin" => {
                i += 1;
                out.bin = Some(take_value(args, i, "run", "--bin")?);
            }
            "--release" => out.release = true,
            "-v" | "--verbose" => out.verbose = true,
            "--target" => {
                i += 1;
                out.target = Some(take_value(args, i, "run", "--target")?);
            }
            "--manifest-path" => {
                i += 1;
                out.manifest_path = Some(PathBuf::from(take_value(
                    args,
                    i,
                    "run",
                    "--manifest-path",
                )?));
            }
            "--runtime-lib" => {
                i += 1;
                out.runtime_lib = Some(PathBuf::from(take_value(args, i, "run", "--runtime-lib")?));
            }
            _ => {
                if let Some(val) = split_eq_flag(arg, &["-p=", "--package="]) {
                    out.package = Some(val.to_string());
                } else if let Some(val) = arg.strip_prefix("--bin=") {
                    out.bin = Some(val.to_string());
                } else if let Some(val) = arg.strip_prefix("--target=") {
                    out.target = Some(val.to_string());
                } else if let Some(val) = arg.strip_prefix("--manifest-path=") {
                    out.manifest_path = Some(PathBuf::from(val));
                } else if let Some(val) = arg.strip_prefix("--runtime-lib=") {
                    out.runtime_lib = Some(PathBuf::from(val));
                } else if arg.starts_with('-') {
                    return Err(CliError::UnknownFlag {
                        subcommand: "run",
                        flag: arg.clone(),
                    });
                } else {
                    return Err(CliError::UnexpectedPositional {
                        subcommand: "run",
                        value: arg.clone(),
                    });
                }
            }
        }
        i += 1;
    }
    Ok(Command::Run(out))
}

fn parse_test(args: &[String]) -> Result<Command, CliError> {
    let mut out = TestArgs::default();
    let mut i = 0;
    while let Some(arg) = args.get(i) {
        match arg.as_str() {
            "-h" | "--help" => return Ok(Command::Help(Some("test".to_string()))),
            "-p" | "--package" => {
                i += 1;
                out.package = Some(take_value(args, i, "test", arg)?);
            }
            "--workspace" => out.workspace = true,
            "--lib" => out.lib = true,
            "--test" => {
                i += 1;
                out.test = Some(take_value(args, i, "test", "--test")?);
            }
            "--release" => out.release = true,
            "--serial" | "--jobs" | "-j" => {
                let value = if arg == "--serial" {
                    "1".to_owned()
                } else {
                    i += 1;
                    take_value(args, i, "test", arg)?
                };
                finchc::testing::set_worker_count(&mut out.workers, &value).map_err(|detail| {
                    CliError::ConflictingFlags {
                        subcommand: "test",
                        detail,
                    }
                })?;
            }
            _ if arg.starts_with("--jobs=") => {
                finchc::testing::set_worker_count(&mut out.workers, &arg[7..]).map_err(
                    |detail| CliError::ConflictingFlags {
                        subcommand: "test",
                        detail,
                    },
                )?;
            }
            "--filter" => {
                i += 1;
                out.filter = Some(take_value(args, i, "test", arg)?);
            }
            _ if arg.starts_with("--filter=") => out.filter = Some(arg[9..].to_owned()),

            "-v" | "--verbose" => out.verbose = true,
            "--target" => {
                i += 1;
                out.target = Some(take_value(args, i, "test", "--target")?);
            }
            "--manifest-path" => {
                i += 1;
                out.manifest_path = Some(PathBuf::from(take_value(
                    args,
                    i,
                    "test",
                    "--manifest-path",
                )?));
            }
            "--runtime-lib" => {
                i += 1;
                out.runtime_lib =
                    Some(PathBuf::from(take_value(args, i, "test", "--runtime-lib")?));
            }
            _ => {
                if let Some(val) = split_eq_flag(arg, &["-p=", "--package="]) {
                    out.package = Some(val.to_string());
                } else if let Some(val) = arg.strip_prefix("--test=") {
                    out.test = Some(val.to_string());
                } else if let Some(val) = arg.strip_prefix("--target=") {
                    out.target = Some(val.to_string());
                } else if let Some(val) = arg.strip_prefix("--manifest-path=") {
                    out.manifest_path = Some(PathBuf::from(val));
                } else if let Some(val) = arg.strip_prefix("--runtime-lib=") {
                    out.runtime_lib = Some(PathBuf::from(val));
                } else if arg.starts_with('-') {
                    return Err(CliError::UnknownFlag {
                        subcommand: "test",
                        flag: arg.clone(),
                    });
                } else if out.filter.is_none() {
                    out.filter = Some(arg.clone());
                } else {
                    return Err(CliError::UnexpectedPositional {
                        subcommand: "test",
                        value: arg.clone(),
                    });
                }
            }
        }
        i += 1;
    }
    if out.lib && out.test.is_some() {
        return Err(CliError::ConflictingFlags {
            subcommand: "test",
            detail: "cannot combine `--lib` and `--test <name>`",
        });
    }
    Ok(Command::Test(out))
}

fn parse_doctest(args: &[String]) -> Result<Command, CliError> {
    let mut out = DoctestArgs::default();
    let mut i = 0;
    while let Some(arg) = args.get(i) {
        match arg.as_str() {
            "-h" | "--help" => return Ok(Command::Help(Some("doctest".to_string()))),
            "--run" => out.run = true,
            "--deny-warnings" => out.deny_warnings = true,
            "--release" => out.release = true,
            "--mdbook-preprocessor" => out.mdbook_preprocessor = true,
            "supports" if out.mdbook_preprocessor => {
                i += 1;
                out.mdbook_supports_renderer = Some(take_value(args, i, "doctest", "supports")?);
            }
            "--target" => {
                i += 1;
                out.target = Some(take_value(args, i, "doctest", "--target")?);
            }
            "--runtime-lib" => {
                i += 1;
                out.runtime_lib = Some(PathBuf::from(take_value(
                    args,
                    i,
                    "doctest",
                    "--runtime-lib",
                )?));
            }
            "--filter" => {
                i += 1;
                out.filter = Some(take_value(args, i, "doctest", "--filter")?);
            }
            _ => {
                if let Some(val) = arg.strip_prefix("--target=") {
                    out.target = Some(val.to_string());
                } else if let Some(val) = arg.strip_prefix("--runtime-lib=") {
                    out.runtime_lib = Some(PathBuf::from(val));
                } else if let Some(val) = arg.strip_prefix("--filter=") {
                    out.filter = Some(val.to_string());
                } else if arg.starts_with('-') {
                    return Err(CliError::UnknownFlag {
                        subcommand: "doctest",
                        flag: arg.clone(),
                    });
                } else if out.mdbook_preprocessor || out.path.is_some() {
                    return Err(CliError::UnexpectedPositional {
                        subcommand: "doctest",
                        value: arg.clone(),
                    });
                } else {
                    out.path = Some(PathBuf::from(arg));
                }
            }
        }
        i += 1;
    }
    Ok(Command::Doctest(out))
}

fn parse_fmt(args: &[String]) -> Result<Command, CliError> {
    let mut out = FmtArgs::default();
    let mut i = 0;
    while let Some(arg) = args.get(i) {
        match arg.as_str() {
            "-h" | "--help" => return Ok(Command::Help(Some("fmt".to_string()))),
            "--check" => out.check = true,
            "-p" | "--package" => {
                i += 1;
                out.package = Some(take_value(args, i, "fmt", arg)?);
            }
            "--workspace" => out.workspace = true,
            "-v" | "--verbose" => out.verbose = true,
            "--manifest-path" => {
                i += 1;
                out.manifest_path = Some(PathBuf::from(take_value(
                    args,
                    i,
                    "fmt",
                    "--manifest-path",
                )?));
            }
            _ => {
                if let Some(val) = split_eq_flag(arg, &["-p=", "--package="]) {
                    out.package = Some(val.to_string());
                } else if let Some(val) = arg.strip_prefix("--manifest-path=") {
                    out.manifest_path = Some(PathBuf::from(val));
                } else if arg.starts_with('-') {
                    return Err(CliError::UnknownFlag {
                        subcommand: "fmt",
                        flag: arg.clone(),
                    });
                } else {
                    out.paths.push(PathBuf::from(arg));
                }
            }
        }
        i += 1;
    }
    Ok(Command::Fmt(out))
}

fn parse_lint(args: &[String]) -> Result<Command, CliError> {
    let mut out = LintArgs::default();
    let mut i = 0;
    while let Some(arg) = args.get(i) {
        match arg.as_str() {
            "-h" | "--help" => return Ok(Command::Help(Some("lint".to_string()))),
            "--fix" => out.fix = true,
            "--dry-run" => out.dry_run = true,
            "--list" => out.list = true,
            "--extended" => out.extended = true,
            "--deny-warnings" => out.deny_warnings = true,
            "-D" => {
                i += 1;
                let val = take_value(args, i, "lint", "-D")?;
                if val == "warnings" {
                    out.deny_warnings = true;
                } else {
                    return Err(CliError::UnknownFlag {
                        subcommand: "lint",
                        flag: format!("-D {val}"),
                    });
                }
            }
            "--allow" => {
                i += 1;
                out.allow.push(take_value(args, i, "lint", "--allow")?);
            }
            "-p" | "--package" => {
                i += 1;
                out.package = Some(take_value(args, i, "lint", arg)?);
            }
            "--workspace" => out.workspace = true,
            "--target" => {
                i += 1;
                out.target = Some(take_value(args, i, "lint", "--target")?);
            }
            "--manifest-path" => {
                i += 1;
                out.manifest_path = Some(PathBuf::from(take_value(
                    args,
                    i,
                    "lint",
                    "--manifest-path",
                )?));
            }
            _ => {
                if let Some(val) = arg.strip_prefix("-D") {
                    if val == "warnings" {
                        out.deny_warnings = true;
                    } else {
                        return Err(CliError::UnknownFlag {
                            subcommand: "lint",
                            flag: arg.clone(),
                        });
                    }
                } else if let Some(val) = arg.strip_prefix("--allow=") {
                    out.allow.push(val.to_string());
                } else if let Some(val) = split_eq_flag(arg, &["-p=", "--package="]) {
                    out.package = Some(val.to_string());
                } else if let Some(val) = arg.strip_prefix("--target=") {
                    out.target = Some(val.to_string());
                } else if let Some(val) = arg.strip_prefix("--manifest-path=") {
                    out.manifest_path = Some(PathBuf::from(val));
                } else if arg.starts_with('-') {
                    return Err(CliError::UnknownFlag {
                        subcommand: "lint",
                        flag: arg.clone(),
                    });
                } else if out.target_path.is_none() {
                    out.target_path = Some(PathBuf::from(arg));
                } else {
                    return Err(CliError::UnexpectedPositional {
                        subcommand: "lint",
                        value: arg.clone(),
                    });
                }
            }
        }
        i += 1;
    }
    Ok(Command::Lint(out))
}

fn parse_tree(args: &[String]) -> Result<Command, CliError> {
    let mut out = TreeArgs::default();
    let mut i = 0;
    while let Some(arg) = args.get(i) {
        match arg.as_str() {
            "-h" | "--help" => return Ok(Command::Help(Some("tree".to_string()))),
            "-p" | "--package" => {
                i += 1;
                out.package = Some(take_value(args, i, "tree", arg)?);
            }
            "--manifest-path" => {
                i += 1;
                out.manifest_path = Some(PathBuf::from(take_value(
                    args,
                    i,
                    "tree",
                    "--manifest-path",
                )?));
            }
            _ => {
                if let Some(val) = split_eq_flag(arg, &["-p=", "--package="]) {
                    out.package = Some(val.to_string());
                } else if let Some(val) = arg.strip_prefix("--manifest-path=") {
                    out.manifest_path = Some(PathBuf::from(val));
                } else if arg.starts_with('-') {
                    return Err(CliError::UnknownFlag {
                        subcommand: "tree",
                        flag: arg.clone(),
                    });
                } else {
                    return Err(CliError::UnexpectedPositional {
                        subcommand: "tree",
                        value: arg.clone(),
                    });
                }
            }
        }
        i += 1;
    }
    Ok(Command::Tree(out))
}

fn parse_clean(args: &[String]) -> Result<Command, CliError> {
    let mut out = CleanArgs::default();
    let mut i = 0;
    while let Some(arg) = args.get(i) {
        match arg.as_str() {
            "-h" | "--help" => return Ok(Command::Help(Some("clean".to_string()))),
            "-v" | "--verbose" => out.verbose = true,
            "--manifest-path" => {
                i += 1;
                out.manifest_path = Some(PathBuf::from(take_value(
                    args,
                    i,
                    "clean",
                    "--manifest-path",
                )?));
            }
            _ => {
                if let Some(val) = arg.strip_prefix("--manifest-path=") {
                    out.manifest_path = Some(PathBuf::from(val));
                } else if arg.starts_with('-') {
                    return Err(CliError::UnknownFlag {
                        subcommand: "clean",
                        flag: arg.clone(),
                    });
                } else {
                    return Err(CliError::UnexpectedPositional {
                        subcommand: "clean",
                        value: arg.clone(),
                    });
                }
            }
        }
        i += 1;
    }
    Ok(Command::Clean(out))
}

pub(super) fn take_value(
    args: &[String],
    idx: usize,
    subcommand: &'static str,
    flag: &str,
) -> Result<String, CliError> {
    args.get(idx)
        .cloned()
        .ok_or_else(|| CliError::MissingValue {
            subcommand,
            flag: flag.to_string(),
        })
}

fn split_eq_flag<'a>(arg: &'a str, prefixes: &[&str]) -> Option<&'a str> {
    for prefix in prefixes {
        if let Some(rest) = arg.strip_prefix(prefix) {
            return Some(rest);
        }
    }
    None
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
}
