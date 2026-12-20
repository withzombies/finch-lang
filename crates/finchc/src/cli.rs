//! Zero-external-dependency CLI argument parser for `finchc`.
//!
//! Supports both `swiftc`-style single-file mode and `cargo`-style `finch.toml`
//! package directory mode across `build`, `run`, `check`, `test`, `new`, `init`,
//! and compiler inspection subcommands (`dump-ast`, `dump-hir`, `dump-mir`,
//! `dump-clif`).

use core::fmt;
use std::path::PathBuf;

/// Top-level parsed `finchc` command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// `finchc build [<path>] [-o <out>] [--release] [--keep-obj] [--runtime-lib <path>] [--target <name>]`
    Build(BuildArgs),
    /// `finchc run [<path>] [--release] [--runtime-lib <path>] [--target <name>] [-- <app-args...>]`
    Run(RunArgs),
    /// Execute the checked MIR in the interpreter.
    Interpret(crate::interpret::InterpretArgs),
    /// `finchc check [<path>] [--target <name>]`
    Check(CheckArgs),
    /// `finchc lint [--deny-warnings | -D warnings] [--allow <code_or_name>] [<path>]`
    Lint(LintArgs),
    /// `finchc test [<path>] [--release] [--runtime-lib <path>] [--target <name>]`
    Test(TestArgs),
    /// `finchc doctest [<path>] [--run] [--deny-warnings] [--release] [--runtime-lib <path>] [--target <name>] [--filter <substr>]`
    Doctest(DoctestArgs),
    /// `finchc new <dir> [--name <pkg>]`
    New(NewArgs),
    /// `finchc init [<dir>] [--name <pkg>]`
    Init(InitArgs),
    /// `finchc dump-ast <path> [--target <name>]`
    DumpAst(DumpArgs),
    /// `finchc dump-hir <path> [--target <name>]`
    DumpHir(DumpArgs),
    /// `finchc dump-mir <path> [--release] [--target <name>]`
    DumpMir(DumpMirArgs),
    /// `finchc dump-clif <path> [--release] [--target <name>]`
    DumpClif(DumpMirArgs),
    /// `finchc --version` / `-V`
    Version,
    /// `finchc --help` / `-h` (optionally for a specific subcommand)
    Help(Option<String>),
}

/// Arguments for `finchc build`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BuildArgs {
    pub path: Option<PathBuf>,
    pub output: Option<PathBuf>,
    pub release: bool,
    pub keep_obj: bool,
    pub runtime_lib: Option<PathBuf>,
    pub target: Option<String>,
    pub no_cache: bool,
}

/// Arguments for `finchc run`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RunArgs {
    pub path: Option<PathBuf>,
    pub release: bool,
    pub runtime_lib: Option<PathBuf>,
    pub target: Option<String>,
    pub no_cache: bool,
    pub app_args: Vec<String>,
}

/// Arguments for `finchc check`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CheckArgs {
    pub path: Option<PathBuf>,
    pub target: Option<String>,
    pub no_cache: bool,
}

/// Arguments for `finchc lint`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LintArgs {
    pub list: bool,
    pub extended: bool,
    pub fix: bool,
    pub dry_run: bool,
    pub path: Option<PathBuf>,
    pub deny_warnings: bool,
    pub allow: Vec<String>,
    pub target: Option<String>,
}

/// Arguments for `finchc test`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TestArgs {
    pub workers: Option<usize>,
    pub filter: Option<String>,
    pub path: Option<PathBuf>,
    pub release: bool,
    pub runtime_lib: Option<PathBuf>,
    pub target: Option<String>,
    pub no_cache: bool,
}

/// Arguments for `finchc doctest`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DoctestArgs {
    pub path: Option<PathBuf>,
    pub run: bool,
    pub deny_warnings: bool,
    pub release: bool,
    pub runtime_lib: Option<PathBuf>,
    pub target: Option<String>,
    pub filter: Option<String>,
    pub mdbook_preprocessor: bool,
    pub mdbook_supports_renderer: Option<String>,
}

/// Arguments for `finchc new`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewArgs {
    pub dir: PathBuf,
    pub name: Option<String>,
}

/// Arguments for `finchc init`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct InitArgs {
    pub dir: Option<PathBuf>,
    pub name: Option<String>,
}

/// Arguments for `finchc dump-ast` and `finchc dump-hir`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DumpArgs {
    pub path: PathBuf,
    pub target: Option<String>,
}

/// Arguments for `finchc dump-mir` and `finchc dump-clif`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DumpMirArgs {
    pub path: PathBuf,
    pub release: bool,
    pub target: Option<String>,
}

/// Error produced while parsing `finchc` CLI arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CliError {
    pub message: String,
    pub usage_hint: Option<String>,
}

impl CliError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            usage_hint: None,
        }
    }

    fn with_hint(mut self, hint: impl Into<String>) -> Self {
        self.usage_hint = Some(hint.into());
        self
    }
}

impl fmt::Display for CliError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.message)?;
        if let Some(hint) = &self.usage_hint {
            write!(f, "\n{hint}")?;
        }
        Ok(())
    }
}

impl std::error::Error for CliError {}

/// Parses CLI arguments (excluding `argv[0]`).
pub fn parse_args<I, S>(args: I) -> Result<Command, CliError>
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    let items: Vec<String> = args.into_iter().map(Into::into).collect();
    let Some(first) = items.first().map(String::as_str) else {
        return Ok(Command::Help(None));
    };

    match first {
        "--version" | "-V" => {
            if items.len() > 1 {
                return Err(CliError::new(format!(
                    "unexpected argument `{}` after `{first}`",
                    items[1]
                )));
            }
            Ok(Command::Version)
        }
        "--help" | "-h" | "help" => {
            let topic = items.get(1).cloned();
            Ok(Command::Help(topic))
        }
        "build" => parse_build(&items[1..]),
        "run" => parse_run(&items[1..]),
        "interpret" => Ok(crate::interpret::parse(&items[1..])
            .map_err(CliError::new)?
            .map_or_else(
                || Command::Help(Some("interpret".into())),
                Command::Interpret,
            )),
        "check" => parse_check(&items[1..]),
        "lint" => parse_lint(&items[1..]),
        "test" => parse_test(&items[1..]),
        "doctest" => parse_doctest(&items[1..]),
        "new" => parse_new(&items[1..]),
        "init" => parse_init(&items[1..]),
        "dump-ast" => parse_dump("dump-ast", &items[1..], Command::DumpAst),
        "dump-hir" => parse_dump("dump-hir", &items[1..], Command::DumpHir),
        "dump-mir" => parse_dump_mir("dump-mir", &items[1..], Command::DumpMir),
        "dump-clif" => parse_dump_mir("dump-clif", &items[1..], Command::DumpClif),
        other => Err(CliError::new(format!("unknown subcommand `{other}`"))
            .with_hint("run `finchc --help` to see available subcommands")),
    }
}

fn parse_build(args: &[String]) -> Result<Command, CliError> {
    let mut out = BuildArgs::default();
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        match arg {
            "-h" | "--help" => return Ok(Command::Help(Some("build".to_string()))),
            "--release" => out.release = true,
            "--keep-obj" => out.keep_obj = true,
            "--no-cache" => out.no_cache = true,
            "-o" | "--output" => {
                let val = take_value(args, &mut i, arg)?;
                out.output = Some(PathBuf::from(val));
            }
            "--runtime-lib" => {
                let val = take_value(args, &mut i, arg)?;
                out.runtime_lib = Some(PathBuf::from(val));
            }
            "--target" => {
                let val = take_value(args, &mut i, arg)?;
                out.target = Some(val);
            }
            _ if arg.starts_with("-o=") => {
                out.output = Some(PathBuf::from(&arg[3..]));
            }
            _ if arg.starts_with("--output=") => {
                out.output = Some(PathBuf::from(&arg[9..]));
            }
            _ if arg.starts_with("--runtime-lib=") => {
                out.runtime_lib = Some(PathBuf::from(&arg[14..]));
            }
            _ if arg.starts_with("--target=") => {
                out.target = Some(arg[9..].to_string());
            }
            _ if arg.starts_with('-') => {
                return Err(
                    CliError::new(format!("unknown option `{arg}` for `finchc build`"))
                        .with_hint("run `finchc build --help` for usage"),
                );
            }
            _ => {
                if out.path.is_some() {
                    return Err(CliError::new(format!(
                        "unexpected extra input path `{arg}` for `finchc build`"
                    )));
                }
                out.path = Some(PathBuf::from(arg));
            }
        }
        i += 1;
    }
    Ok(Command::Build(out))
}

fn parse_run(args: &[String]) -> Result<Command, CliError> {
    let mut out = RunArgs::default();
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        if arg == "--" {
            out.app_args = args[i + 1..].to_vec();
            break;
        }
        match arg {
            "-h" | "--help" => return Ok(Command::Help(Some("run".to_string()))),
            "--release" => out.release = true,
            "--no-cache" => out.no_cache = true,
            "--runtime-lib" => {
                let val = take_value(args, &mut i, arg)?;
                out.runtime_lib = Some(PathBuf::from(val));
            }
            "--target" => {
                let val = take_value(args, &mut i, arg)?;
                out.target = Some(val);
            }
            _ if arg.starts_with("--runtime-lib=") => {
                out.runtime_lib = Some(PathBuf::from(&arg[14..]));
            }
            _ if arg.starts_with("--target=") => {
                out.target = Some(arg[9..].to_string());
            }
            _ if arg.starts_with('-') => {
                return Err(
                    CliError::new(format!("unknown option `{arg}` for `finchc run`")).with_hint(
                        "pass application flags after `--` (e.g. `finchc run -- --my-flag`)",
                    ),
                );
            }
            _ => {
                if out.path.is_some() {
                    return Err(CliError::new(format!(
                        "unexpected extra input path `{arg}` for `finchc run`"
                    ))
                    .with_hint("pass application arguments after `--`"));
                }
                out.path = Some(PathBuf::from(arg));
            }
        }
        i += 1;
    }
    Ok(Command::Run(out))
}

fn parse_check(args: &[String]) -> Result<Command, CliError> {
    let mut out = CheckArgs::default();
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        match arg {
            "-h" | "--help" => return Ok(Command::Help(Some("check".to_string()))),
            "--no-cache" => out.no_cache = true,
            "--target" => {
                let val = take_value(args, &mut i, arg)?;
                out.target = Some(val);
            }
            _ if arg.starts_with("--target=") => {
                out.target = Some(arg[9..].to_string());
            }
            _ if arg.starts_with('-') => {
                return Err(CliError::new(format!(
                    "unknown option `{arg}` for `finchc check`"
                )));
            }
            _ => {
                if out.path.is_some() {
                    return Err(CliError::new(format!(
                        "unexpected extra input path `{arg}` for `finchc check`"
                    )));
                }
                out.path = Some(PathBuf::from(arg));
            }
        }
        i += 1;
    }
    Ok(Command::Check(out))
}

fn parse_lint(args: &[String]) -> Result<Command, CliError> {
    let mut out = LintArgs::default();
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        match arg {
            "-h" | "--help" => return Ok(Command::Help(Some("lint".to_string()))),
            "--fix" => out.fix = true,
            "--dry-run" => out.dry_run = true,
            "--list" => out.list = true,
            "--extended" => out.extended = true,
            "--deny-warnings" => out.deny_warnings = true,
            "-D" => {
                let val = take_value(args, &mut i, arg)?;
                if val == "warnings" {
                    out.deny_warnings = true;
                } else {
                    return Err(CliError::new(format!(
                        "unknown option `-D {val}` for `finchc lint`"
                    )));
                }
            }
            "--allow" => {
                let val = take_value(args, &mut i, arg)?;
                out.allow.push(val);
            }
            "--target" => {
                let val = take_value(args, &mut i, arg)?;
                out.target = Some(val);
            }
            _ if arg.starts_with("-D") => {
                if &arg[2..] == "warnings" {
                    out.deny_warnings = true;
                } else {
                    return Err(CliError::new(format!(
                        "unknown option `{arg}` for `finchc lint`"
                    )));
                }
            }
            _ if arg.starts_with("--allow=") => {
                out.allow.push(arg[8..].to_string());
            }
            _ if arg.starts_with("--target=") => {
                out.target = Some(arg[9..].to_string());
            }
            _ if arg.starts_with('-') => {
                return Err(CliError::new(format!(
                    "unknown option `{arg}` for `finchc lint`"
                )));
            }
            _ => {
                if out.path.is_some() {
                    return Err(CliError::new(format!(
                        "unexpected extra input path `{arg}` for `finchc lint`"
                    )));
                }
                out.path = Some(PathBuf::from(arg));
            }
        }
        i += 1;
    }
    Ok(Command::Lint(out))
}

fn parse_test(args: &[String]) -> Result<Command, CliError> {
    let mut out = TestArgs::default();
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        match arg {
            "-h" | "--help" => return Ok(Command::Help(Some("test".to_string()))),
            "--release" => out.release = true,
            "--filter" => out.filter = Some(take_value(args, &mut i, arg)?),
            _ if arg.starts_with("--filter=") => out.filter = Some(arg[9..].to_owned()),
            "--serial" | "--jobs" | "-j" => {
                let value = if arg == "--serial" {
                    "1".to_owned()
                } else {
                    take_value(args, &mut i, arg)?
                };
                crate::testing::set_worker_count(&mut out.workers, &value)
                    .map_err(CliError::new)?;
            }
            _ if arg.starts_with("--jobs=") => {
                crate::testing::set_worker_count(&mut out.workers, &arg[7..])
                    .map_err(CliError::new)?;
            }

            "--no-cache" => out.no_cache = true,
            "--runtime-lib" => {
                let val = take_value(args, &mut i, arg)?;
                out.runtime_lib = Some(PathBuf::from(val));
            }
            "--target" => {
                let val = take_value(args, &mut i, arg)?;
                out.target = Some(val);
            }
            _ if arg.starts_with("--runtime-lib=") => {
                out.runtime_lib = Some(PathBuf::from(&arg[14..]));
            }
            _ if arg.starts_with("--target=") => {
                out.target = Some(arg[9..].to_string());
            }
            _ if arg.starts_with('-') => {
                return Err(CliError::new(format!(
                    "unknown option `{arg}` for `finchc test`"
                )));
            }
            _ => {
                if out.path.is_some() {
                    return Err(CliError::new(format!(
                        "unexpected extra input path `{arg}` for `finchc test`"
                    )));
                }
                out.path = Some(PathBuf::from(arg));
            }
        }
        i += 1;
    }
    Ok(Command::Test(out))
}

fn parse_doctest(args: &[String]) -> Result<Command, CliError> {
    let mut out = DoctestArgs::default();
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        match arg {
            "-h" | "--help" => return Ok(Command::Help(Some("doctest".to_string()))),
            "--run" => out.run = true,
            "--deny-warnings" => out.deny_warnings = true,
            "--release" => out.release = true,
            "--mdbook-preprocessor" => out.mdbook_preprocessor = true,
            "supports" if out.mdbook_preprocessor => {
                let renderer = take_value(args, &mut i, "supports")?;
                out.mdbook_supports_renderer = Some(renderer);
            }
            "--runtime-lib" => {
                let val = take_value(args, &mut i, arg)?;
                out.runtime_lib = Some(PathBuf::from(val));
            }
            "--target" => {
                let val = take_value(args, &mut i, arg)?;
                out.target = Some(val);
            }
            "--filter" => {
                let val = take_value(args, &mut i, arg)?;
                out.filter = Some(val);
            }
            _ if arg.starts_with("--runtime-lib=") => {
                out.runtime_lib = Some(PathBuf::from(&arg[14..]));
            }
            _ if arg.starts_with("--target=") => {
                out.target = Some(arg[9..].to_string());
            }
            _ if arg.starts_with("--filter=") => {
                out.filter = Some(arg[9..].to_string());
            }
            _ if arg.starts_with('-') => {
                return Err(CliError::new(format!(
                    "unknown option `{arg}` for `finchc doctest`"
                )));
            }
            _ => {
                if out.mdbook_preprocessor || out.path.is_some() {
                    return Err(CliError::new(format!(
                        "unexpected extra input path `{arg}` for `finchc doctest`"
                    )));
                }
                out.path = Some(PathBuf::from(arg));
            }
        }
        i += 1;
    }
    Ok(Command::Doctest(out))
}

fn parse_new(args: &[String]) -> Result<Command, CliError> {
    let mut dir: Option<PathBuf> = None;
    let mut name: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        match arg {
            "-h" | "--help" => return Ok(Command::Help(Some("new".to_string()))),
            "--name" => {
                let val = take_value(args, &mut i, arg)?;
                name = Some(val);
            }
            _ if arg.starts_with("--name=") => {
                name = Some(arg[7..].to_string());
            }
            _ if arg.starts_with('-') => {
                return Err(CliError::new(format!(
                    "unknown option `{arg}` for `finchc new`"
                )));
            }
            _ => {
                if dir.is_some() {
                    return Err(CliError::new(format!(
                        "unexpected extra argument `{arg}` for `finchc new`"
                    )));
                }
                dir = Some(PathBuf::from(arg));
            }
        }
        i += 1;
    }
    let dir = dir.ok_or_else(|| {
        CliError::new("missing required `<dir>` argument for `finchc new`")
            .with_hint("usage: finchc new <dir> [--name <pkg>]")
    })?;
    Ok(Command::New(NewArgs { dir, name }))
}

fn parse_init(args: &[String]) -> Result<Command, CliError> {
    let mut out = InitArgs::default();
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        match arg {
            "-h" | "--help" => return Ok(Command::Help(Some("init".to_string()))),
            "--name" => {
                let val = take_value(args, &mut i, arg)?;
                out.name = Some(val);
            }
            _ if arg.starts_with("--name=") => {
                out.name = Some(arg[7..].to_string());
            }
            _ if arg.starts_with('-') => {
                return Err(CliError::new(format!(
                    "unknown option `{arg}` for `finchc init`"
                )));
            }
            _ => {
                if out.dir.is_some() {
                    return Err(CliError::new(format!(
                        "unexpected extra argument `{arg}` for `finchc init`"
                    )));
                }
                out.dir = Some(PathBuf::from(arg));
            }
        }
        i += 1;
    }
    Ok(Command::Init(out))
}

fn parse_dump(
    cmd: &str,
    args: &[String],
    wrap: fn(DumpArgs) -> Command,
) -> Result<Command, CliError> {
    let mut path: Option<PathBuf> = None;
    let mut target: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        match arg {
            "-h" | "--help" => return Ok(Command::Help(Some(cmd.to_string()))),
            "--target" => {
                target = Some(take_value(args, &mut i, arg)?);
            }
            _ if arg.starts_with("--target=") => {
                target = Some(arg[9..].to_string());
            }
            _ if arg.starts_with('-') => {
                return Err(CliError::new(format!(
                    "unknown option `{arg}` for `finchc {cmd}`"
                )));
            }
            _ => {
                if path.is_some() {
                    return Err(CliError::new(format!(
                        "unexpected extra input path `{arg}` for `finchc {cmd}`"
                    )));
                }
                path = Some(PathBuf::from(arg));
            }
        }
        i += 1;
    }
    let path = path.ok_or_else(|| {
        CliError::new(format!("missing required `<path>` for `finchc {cmd}`"))
            .with_hint(format!("usage: finchc {cmd} <path> [--target <name>]"))
    })?;
    Ok(wrap(DumpArgs { path, target }))
}

fn parse_dump_mir(
    cmd: &str,
    args: &[String],
    wrap: fn(DumpMirArgs) -> Command,
) -> Result<Command, CliError> {
    let mut path: Option<PathBuf> = None;
    let mut release = false;
    let mut target: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        match arg {
            "-h" | "--help" => return Ok(Command::Help(Some(cmd.to_string()))),
            "--release" => release = true,
            "--target" => {
                target = Some(take_value(args, &mut i, arg)?);
            }
            _ if arg.starts_with("--target=") => {
                target = Some(arg[9..].to_string());
            }
            _ if arg.starts_with('-') => {
                return Err(CliError::new(format!(
                    "unknown option `{arg}` for `finchc {cmd}`"
                )));
            }
            _ => {
                if path.is_some() {
                    return Err(CliError::new(format!(
                        "unexpected extra input path `{arg}` for `finchc {cmd}`"
                    )));
                }
                path = Some(PathBuf::from(arg));
            }
        }
        i += 1;
    }
    let path = path.ok_or_else(|| {
        CliError::new(format!("missing required `<path>` for `finchc {cmd}`")).with_hint(format!(
            "usage: finchc {cmd} <path> [--release] [--target <name>]"
        ))
    })?;
    Ok(wrap(DumpMirArgs {
        path,
        release,
        target,
    }))
}

fn take_value(args: &[String], idx: &mut usize, flag: &str) -> Result<String, CliError> {
    *idx += 1;
    args.get(*idx)
        .cloned()
        .ok_or_else(|| CliError::new(format!("option `{flag}` requires a value")))
}

/// Both drivers accept the same platform names on target-aware commands.
pub fn with_target_help(topic: Option<&str>, usage: String) -> String {
    if matches!(
        topic,
        None | Some(
            "check"
                | "build"
                | "run"
                | "test"
                | "lint"
                | "doctest"
                | "dump-ast"
                | "dump-hir"
                | "dump-mir"
                | "dump-clif"
        )
    ) {
        let names = finch_abi::SupportedTarget::ALL
            .map(|target| target.finch_name())
            .join(", ");
        format!(
            "{}\n\nUse --target with {names} or a toolchain triple.",
            usage.trim_end()
        )
    } else {
        usage
    }
}

/// Renders top-level or per-subcommand usage text.
pub fn render_help(topic: Option<&str>) -> String {
    let help = match topic {
        Some("build") => "\
Usage: finchc build [<path>] [options]

Compile a single `.finch` source file or `finch.toml` package to a standalone executable.

Options:
  -o, --output <path>       Write output executable to <path>
  --release                 Enable optimizations and disable `assert` checks
  --keep-obj                Keep the emitted `.o` object file alongside the binary
  --runtime-lib <path>      Explicit path to `libfinch_rt.a`
  --target <name>           Select the target platform
  --no-cache                Disable `.finch-cache/` reuse
  -h, --help                Show this help"
            .to_string(),
        Some("run") => "\
Usage: finchc run [<path>] [options] [-- <app-args...>]

Build and run a `.finch` file or `finch.toml` package.

Options:
  --release                 Build in release mode
  --runtime-lib <path>      Explicit path to `libfinch_rt.a`
  --target <name>           Select the target platform
  --no-cache                Disable `.finch-cache/` reuse
  -h, --help                Show this help"
            .to_string(),
        Some("check") => "\
Usage: finchc check [<path>] [options]

Type-check and verify a `.finch` file or `finch.toml` package without emitting or linking.

Options:
  --target <name>           Select the target platform
  --no-cache                Disable `.finch-cache/` reuse
  -h, --help                Show this help"
            .to_string(),
        Some("lint") => "\
Usage: finchc lint [<path>] [options]

Type-check and run static lint rules on a `.finch` file or package directory.

Options:
  --list                        Show all rules, groups and available fixes
  --extended                    Include additional checks for API design
  --fix                         Apply checked edits, then report remaining warnings
  --dry-run                     Preview edits without writing (also with --fix)
  --deny-warnings, -D warnings  Exit with status 1 if any lint warnings are emitted
  --allow <code_or_name>        Suppress a lint rule (e.g. `L0001` or `never-mutated-var`)
  --target <name>               Select the target platform
  -h, --help                    Show this help"
            .to_string(),
        Some("test") => "\
Usage: finchc test [<path>] [options]

Build and run `@Test` suites in a `.finch` file or `finch.toml` package.

Options:
  --filter <substring>      Select by function or indexed case name
  --jobs <count>, -j        Run cases in at most this many independent processes
  --serial                  Run the suite in one shared process (default)
  --release                 Build test binary in release mode
  --runtime-lib <path>      Explicit path to `libfinch_rt.a`
  --target <name>           Select the target platform
  --no-cache                Disable `.finch-cache/` reuse
  -h, --help                Show this help"
            .to_string(),
        Some("doctest") => "\
Usage: finchc doctest [<path>] [options]

Extract, lint, type-check and verify ` ```finch ` code blocks inside Markdown files.

Options:
  --deny-warnings           Fail doctests with lint warnings (including in mdBook)
  --run                     Compile and execute runnable `finch` blocks (assert exit code 0)
  --release                 Build executed doctests in release mode
  --runtime-lib <path>      Explicit path to `libfinch_rt.a`
  --target <name>           Select the target platform
  --filter <substr>         Run only doctests whose `<file>:<line> (doctest #<n>)` matches
  --mdbook-preprocessor     Run as an mdBook custom preprocessor (supports `[supports <renderer>]`)
  -h, --help                Show this help"
            .to_string(),
        Some("new") => "\
Usage: finchc new <dir> [--name <pkg>]

Create a new Finch package directory containing `finch.toml`, `src/main.finch`, and `.gitignore`."
            .to_string(),
        Some("init") => "\
Usage: finchc init [<dir>] [--name <pkg>]

Initialize a Finch package inside an existing directory (defaults to `.`)."
            .to_string(),
        Some("interpret") => crate::interpret::help("finchc"),
        Some(cmd @ ("dump-ast" | "dump-hir")) => format!(
            "Usage: finchc {cmd} <path> [--target <name>]\n\nPrint compiler IR for `<path>`."
        ),
        Some(cmd @ ("dump-mir" | "dump-clif")) => format!(
            "Usage: finchc {cmd} <path> [--release] [--target <name>]\n\nPrint verified compiler IR for `<path>`."
        ),
        _ => format!(
            "\
{}
Native application compiler and package driver for Finch.

Usage:
  finchc <command> [options]

Commands:
  build [<path>]       Compile a `.finch` file or `finch.toml` package to a native binary
  run [<path>]         Compile and run a `.finch` file or package (`-- <args...>` forwarded)
  check [<path>]       Run front-end semantic & safety checks without linking
  lint [<path>]        Run static lint checks (`--deny-warnings` to fail on warnings)
  test [<path>]        Discover and execute `@Test` functions
  doctest [<path>]     Check (and optionally `--run`) Markdown ` ```finch ` doctests
  new <dir>            Create a new Finch package directory
  init [<dir>]         Initialize a Finch package in an existing directory
  dump-ast <path>      Print parsed AST for inspection
  dump-hir <path>      Print typed HIR & semantic facts for inspection
  interpret [<path>]   Execute verified MIR without linking, or compare optimizations
  dump-mir <path>      Print verified MIR for inspection
  dump-clif <path>     Print verified Cranelift IR for inspection

Global options:
  -V, --version        Print version information
  -h, --help           Print help information",
            crate::version_string()
        ),
    };
    with_target_help(topic, help)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_build_single_file_and_flags() {
        let cmd = parse_args([
            "build",
            "answer.finch",
            "-o",
            "/tmp/answer",
            "--release",
            "--keep-obj",
            "--runtime-lib",
            "/opt/libfinch_rt.a",
            "--target=aarch64-apple-darwin",
        ])
        .expect("parse build");

        assert_eq!(
            cmd,
            Command::Build(BuildArgs {
                path: Some(PathBuf::from("answer.finch")),
                output: Some(PathBuf::from("/tmp/answer")),
                release: true,
                keep_obj: true,
                runtime_lib: Some(PathBuf::from("/opt/libfinch_rt.a")),
                target: Some("aarch64-apple-darwin".to_string()),
                no_cache: false,
            })
        );
    }

    #[test]
    fn parses_run_forwarding_args_after_double_dash() {
        let cmd = parse_args([
            "run",
            "app/",
            "--release",
            "--",
            "--finch-par-map-default=4",
            "--port",
            "8080",
        ])
        .expect("parse run");

        assert_eq!(
            cmd,
            Command::Run(RunArgs {
                path: Some(PathBuf::from("app/")),
                release: true,
                runtime_lib: None,
                target: None,
                no_cache: false,
                app_args: vec![
                    "--finch-par-map-default=4".to_string(),
                    "--port".to_string(),
                    "8080".to_string(),
                ],
            })
        );
    }

    #[test]
    fn parses_check_test_new_init_and_dumps() {
        assert_eq!(
            parse_args(["check", "pkg", "--target", "x86_64-unknown-linux-gnu"]).unwrap(),
            Command::Check(CheckArgs {
                path: Some(PathBuf::from("pkg")),
                target: Some("x86_64-unknown-linux-gnu".to_string()),
                no_cache: false,
            })
        );
        assert_eq!(
            parse_args(["test", "--release", "--runtime-lib=/tmp/rt.a"]).unwrap(),
            Command::Test(TestArgs {
                path: None,
                filter: None,
                workers: None,
                release: true,
                runtime_lib: Some(PathBuf::from("/tmp/rt.a")),
                target: None,
                no_cache: false,
            })
        );
        assert_eq!(
            parse_args(["new", "my_app", "--name", "demo"]).unwrap(),
            Command::New(NewArgs {
                dir: PathBuf::from("my_app"),
                name: Some("demo".to_string()),
            })
        );
        assert_eq!(
            parse_args(["init"]).unwrap(),
            Command::Init(InitArgs {
                dir: None,
                name: None,
            })
        );
        assert_eq!(
            parse_args(["dump-ast", "hello.finch"]).unwrap(),
            Command::DumpAst(DumpArgs {
                path: PathBuf::from("hello.finch"),
                target: None,
            })
        );
        assert_eq!(
            parse_args(["dump-hir", "hello.finch"]).unwrap(),
            Command::DumpHir(DumpArgs {
                path: PathBuf::from("hello.finch"),
                target: None,
            })
        );
        assert_eq!(
            parse_args(["dump-mir", "hello.finch", "--release"]).unwrap(),
            Command::DumpMir(DumpMirArgs {
                path: PathBuf::from("hello.finch"),
                release: true,
                target: None,
            })
        );
        assert_eq!(
            parse_args(["dump-clif", "hello.finch"]).unwrap(),
            Command::DumpClif(DumpMirArgs {
                path: PathBuf::from("hello.finch"),
                release: false,
                target: None,
            })
        );
        assert_eq!(parse_args(["--version"]).unwrap(), Command::Version);
        assert_eq!(parse_args(["--help"]).unwrap(), Command::Help(None));
        assert_eq!(
            parse_args(["build", "--help"]).unwrap(),
            Command::Help(Some("build".to_string()))
        );
    }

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
    fn rejects_invalid_flags_and_missing_values() {
        assert!(parse_args(["bogus"]).is_err());
        assert!(parse_args(["build", "-o"]).is_err());
        assert!(parse_args(["build", "--unknown"]).is_err());
        assert!(parse_args(["new"]).is_err());
        assert!(parse_args(["dump-ast"]).is_err());
        assert!(parse_args(["build", "a.finch", "b.finch"]).is_err());
    }
}
