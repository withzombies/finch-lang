//! Zero-external-dependency CLI argument parser for `finchc`.
//!
//! Supports both `swiftc`-style single-file mode and `cargo`-style `finch.toml`
//! package directory mode across `build`, `run`, `check`, `test`, `new`, `init`,
//! and compiler inspection subcommands (`dump-ast`, `dump-hir`, `dump-mir`,
//! `dump-clif`).

use crate::args::{ArgError, Args, Parsed};
pub use crate::doctest::command::DoctestArgs;
use crate::testing::RunOptions;
use core::fmt;
use std::path::PathBuf;

/// Top-level parsed `finchc` command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// Compile and link an executable.
    Build(BuildArgs),
    /// Build an executable and run it.
    Run(RunArgs),
    /// Execute the checked MIR in the interpreter.
    Interpret(crate::interpret::InterpretArgs),
    /// Check without emitting or linking.
    Check(CheckArgs),
    /// Check and run the lint rules.
    Lint(LintArgs),
    /// Build and run the `@Test` functions.
    Test(TestArgs),
    /// Check the Finch examples in Markdown.
    Doctest(DoctestArgs),
    /// Create a package in a new directory.
    New(NewArgs),
    /// Create a package in an existing directory.
    Init(InitArgs),
    /// Print one stage of the compiler for inspection.
    Dump { stage: DumpStage, args: DumpArgs },
    /// Print the version, and with `verbose` the runtime sources.
    Version { verbose: bool },
    /// Print the help of `finchc` or of one subcommand.
    Help(Option<String>),
}

/// What `build`, `run` and `test` all need to compile a program.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CompileOptions {
    pub path: Option<PathBuf>,
    pub target: Option<String>,
    pub release: bool,
    pub runtime_lib: Option<PathBuf>,
}

impl CompileOptions {
    /// Take the current argument if it is `--release`, `--runtime-lib` or
    /// `--target`. The path stays with the command, which may refuse it.
    pub fn accept(&mut self, args: &mut Args) -> Result<bool, ArgError> {
        if args.current() == "--release" {
            self.release = true;
        } else if let Some(v) = args.value(&["--runtime-lib"])? {
            self.runtime_lib = Some(v.into());
        } else if let Some(v) = args.value(&["--target"])? {
            self.target = Some(v);
        } else {
            return Ok(false);
        }
        Ok(true)
    }
}

/// Arguments for `finchc build`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BuildArgs {
    pub compile: CompileOptions,
    pub output: Option<PathBuf>,
    pub keep_obj: bool,
}

/// Arguments for `finchc run`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RunArgs {
    pub compile: CompileOptions,
    pub app_args: Vec<String>,
}

/// Arguments for `finchc check`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CheckArgs {
    pub path: Option<PathBuf>,
    pub target: Option<String>,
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
    pub run: RunOptions,
    /// Parts of the names of the tests to run, or none for all of them.
    pub filters: Vec<String>,
    pub compile: CompileOptions,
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

/// The stage that a `finchc dump-*` command prints.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DumpStage {
    Ast,
    Hir,
    Mir,
    Clif,
}

impl DumpStage {
    /// The AST and the HIR are the same in both profiles.
    const fn takes_release(self) -> bool {
        matches!(self, Self::Mir | Self::Clif)
    }
}

/// Arguments for the `finchc dump-*` commands. `release` is for MIR and CLIF.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DumpArgs {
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

    let rest = &items[1..];
    match first {
        "--version" | "-V" => {
            let verbose = matches!(rest.first().map(String::as_str), Some("-v" | "--verbose"));
            if let Some(extra) = rest.get(usize::from(verbose)) {
                return Err(CliError::new(format!(
                    "unexpected argument `{extra}` after `{first}`"
                )));
            }
            Ok(Command::Version { verbose })
        }
        "--help" | "-h" | "help" => Ok(Command::Help(rest.first().cloned())),
        "build" => finish(first, parse_build(rest), Command::Build),
        "run" => finish(first, parse_run(rest), Command::Run),
        "interpret" => finish(first, crate::interpret::parse(rest), Command::Interpret),
        "check" => finish(first, parse_check(rest), Command::Check),
        "lint" => finish(first, parse_lint(rest), Command::Lint),
        "test" => finish(first, parse_test(rest), Command::Test),
        "doctest" => finish(first, DoctestArgs::parse(rest), Command::Doctest),
        "new" => finish(first, parse_new(rest), Command::New),
        "init" => finish(first, parse_init(rest), Command::Init),
        "dump-ast" => finish_dump(first, DumpStage::Ast, rest),
        "dump-hir" => finish_dump(first, DumpStage::Hir, rest),
        "dump-mir" => finish_dump(first, DumpStage::Mir, rest),
        "dump-clif" => finish_dump(first, DumpStage::Clif, rest),
        other => Err(CliError::new(format!("unknown subcommand `{other}`"))
            .with_hint("run `finchc --help` to see available subcommands")),
    }
}

fn finish_dump(cmd: &str, stage: DumpStage, rest: &[String]) -> Result<Command, CliError> {
    finish(cmd, parse_dump(stage, rest), |args| Command::Dump {
        stage,
        args,
    })
}

fn finish<T>(
    cmd: &str,
    parsed: Parsed<T>,
    wrap: impl FnOnce(T) -> Command,
) -> Result<Command, CliError> {
    match parsed {
        Ok(Some(args)) => Ok(wrap(args)),
        Ok(None) => Ok(Command::Help(Some(cmd.to_owned()))),
        Err(err) => Err(explain(cmd, err)),
    }
}

fn explain(cmd: &str, err: ArgError) -> CliError {
    match err {
        ArgError::MissingValue(flag) => CliError::new(format!("option `{flag}` requires a value")),
        ArgError::MissingArgument(arg) => {
            let (noun, usage) = match cmd {
                "new" => (" argument", "[--name <pkg>]"),
                "dump-mir" | "dump-clif" => ("", "[--release] [--target <name>]"),
                _ => ("", "[--target <name>]"),
            };
            CliError::new(format!(
                "missing required `<{arg}>`{noun} for `finchc {cmd}`"
            ))
            .with_hint(format!("usage: finchc {cmd} <{arg}> {usage}"))
        }
        ArgError::UnknownFlag(flag) => {
            let err = CliError::new(format!("unknown option `{flag}` for `finchc {cmd}`"));
            match cmd {
                "build" => err.with_hint("run `finchc build --help` for usage"),
                "run" => err.with_hint(
                    "pass application flags after `--` (e.g. `finchc run -- --my-flag`)",
                ),
                _ => err,
            }
        }
        ArgError::ExtraPath(path) => {
            let noun = match cmd {
                "new" | "init" => "argument",
                _ => "input path",
            };
            let err = CliError::new(format!(
                "unexpected extra {noun} `{path}` for `finchc {cmd}`"
            ));
            match cmd {
                "run" => err.with_hint("pass application arguments after `--`"),
                "interpret" => err.with_hint("pass program arguments after `--`"),
                _ => err,
            }
        }
        ArgError::InvalidValue { flag, expected } => {
            CliError::new(format!("option `{flag}` expects {expected}"))
        }
        ArgError::Conflict(detail) => CliError::new(detail),
    }
}

fn parse_build(args: &[String]) -> Parsed<BuildArgs> {
    let mut out = BuildArgs::default();
    let mut args = Args::new(args);
    while let Some(arg) = args.advance() {
        match arg {
            "-h" | "--help" => return Ok(None),
            "--keep-obj" => out.keep_obj = true,
            _ if out.compile.accept(&mut args)? => {}
            _ if let Some(v) = args.value(&["-o", "--output"])? => out.output = Some(v.into()),
            _ => args.positional(&mut out.compile.path)?,
        }
    }
    Ok(Some(out))
}

fn parse_run(args: &[String]) -> Parsed<RunArgs> {
    let mut out = RunArgs::default();
    let mut args = Args::new(args);
    while let Some(arg) = args.advance() {
        match arg {
            "-h" | "--help" => return Ok(None),
            "--" => out.app_args = args.remaining(),
            _ if out.compile.accept(&mut args)? => {}
            _ => args.positional(&mut out.compile.path)?,
        }
    }
    Ok(Some(out))
}

fn parse_check(args: &[String]) -> Parsed<CheckArgs> {
    let mut out = CheckArgs::default();
    let mut args = Args::new(args);
    while let Some(arg) = args.advance() {
        match arg {
            "-h" | "--help" => return Ok(None),
            _ if let Some(v) = args.value(&["--target"])? => out.target = Some(v),
            _ => args.positional(&mut out.path)?,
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
            "--fix" => out.fix = true,
            "--dry-run" => out.dry_run = true,
            "--list" => out.list = true,
            "--extended" => out.extended = true,
            _ if args.denies_warnings()? => out.deny_warnings = true,
            _ if let Some(v) = args.value(&["--allow"])? => out.allow.push(v),
            _ if let Some(v) = args.value(&["--target"])? => out.target = Some(v),
            _ => args.positional(&mut out.path)?,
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
            _ if args.test_run(&mut out.run)? => {}
            _ if out.compile.accept(&mut args)? => {}
            _ if let Some(v) = args.value(&["--filter"])? => out.filters.push(v),
            _ => args.positional(&mut out.compile.path)?,
        }
    }
    Ok(Some(out))
}

fn parse_init(args: &[String]) -> Parsed<InitArgs> {
    let mut out = InitArgs::default();
    let mut args = Args::new(args);
    while let Some(arg) = args.advance() {
        match arg {
            "-h" | "--help" => return Ok(None),
            _ if let Some(v) = args.value(&["--name"])? => out.name = Some(v),
            _ => args.positional(&mut out.dir)?,
        }
    }
    Ok(Some(out))
}

fn parse_new(args: &[String]) -> Parsed<NewArgs> {
    let Some(InitArgs { dir, name }) = parse_init(args)? else {
        return Ok(None);
    };
    let dir = dir.ok_or(ArgError::MissingArgument("dir"))?;
    Ok(Some(NewArgs { dir, name }))
}

fn parse_dump(stage: DumpStage, args: &[String]) -> Parsed<DumpArgs> {
    let mut path = None;
    let mut release = false;
    let mut target = None;
    let mut args = Args::new(args);
    while let Some(arg) = args.advance() {
        match arg {
            "-h" | "--help" => return Ok(None),
            "--release" if stage.takes_release() => release = true,
            _ if let Some(v) = args.value(&["--target"])? => target = Some(v),
            _ => args.positional(&mut path)?,
        }
    }
    let path = path.ok_or(ArgError::MissingArgument("path"))?;
    Ok(Some(DumpArgs {
        path,
        release,
        target,
    }))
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
  -h, --help                Show this help"
            .to_string(),
        Some("run") => "\
Usage: finchc run [<path>] [options] [-- <app-args...>]

Build and run a `.finch` file or `finch.toml` package.

Options:
  --release                 Build in release mode
  --runtime-lib <path>      Explicit path to `libfinch_rt.a`
  --target <name>           Select the target platform
  -h, --help                Show this help"
            .to_string(),
        Some("check") => "\
Usage: finchc check [<path>] [options]

Type-check and verify a `.finch` file or `finch.toml` package without emitting or linking.

Options:
  --target <name>           Select the target platform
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
Each test case runs in a process of its own, with a limit of 60 seconds unless
it names another one.

Options:
  --filter <substring>      Select by function or indexed case name. Give it again to add more
  --jobs <count>, -j        Run at most this many cases at a time (default: one for each core)
  --repeat <count>          Run each case this often. It fails if one run does
  --tries <count>           Make so many tries of each test that takes a `testing.Draw`
  --seed <number>           Give these tests other values (default: 1)
  --deny-skips              Fail if a test skips itself
  --release                 Build test binary in release mode
  --runtime-lib <path>      Explicit path to `libfinch_rt.a`
  --target <name>           Select the target platform
  -h, --help                Show this help"
            .to_string(),
        Some("doctest") => crate::doctest::command::help("finchc"),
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
  -V, --version        Print version information (`--verbose` adds the runtime sources)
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
                compile: CompileOptions {
                    path: Some(PathBuf::from("answer.finch")),
                    target: Some("aarch64-apple-darwin".to_string()),
                    release: true,
                    runtime_lib: Some(PathBuf::from("/opt/libfinch_rt.a")),
                },
                output: Some(PathBuf::from("/tmp/answer")),
                keep_obj: true,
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
                compile: CompileOptions {
                    path: Some(PathBuf::from("app/")),
                    target: None,
                    release: true,
                    runtime_lib: None,
                },
                app_args: vec![
                    "--finch-par-map-default=4".to_string(),
                    "--port".to_string(),
                    "8080".to_string(),
                ],
            })
        );
    }

    fn dump(stage: DumpStage, release: bool) -> Command {
        Command::Dump {
            stage,
            args: DumpArgs {
                path: PathBuf::from("hello.finch"),
                release,
                target: None,
            },
        }
    }

    #[test]
    fn parses_check_test_new_init_and_dumps() {
        assert_eq!(
            parse_args(["check", "pkg", "--target", "x86_64-unknown-linux-gnu"]).unwrap(),
            Command::Check(CheckArgs {
                path: Some(PathBuf::from("pkg")),
                target: Some("x86_64-unknown-linux-gnu".to_string()),
            })
        );
        assert_eq!(
            parse_args([
                "test",
                "--release",
                "--deny-skips",
                "--runtime-lib=/tmp/rt.a"
            ])
            .unwrap(),
            Command::Test(TestArgs {
                filters: Vec::new(),
                run: RunOptions {
                    deny_skips: true,
                    ..RunOptions::default()
                },
                compile: CompileOptions {
                    path: None,
                    target: None,
                    release: true,
                    runtime_lib: Some(PathBuf::from("/tmp/rt.a")),
                },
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
            dump(DumpStage::Ast, false)
        );
        assert_eq!(
            parse_args(["dump-hir", "hello.finch"]).unwrap(),
            dump(DumpStage::Hir, false)
        );
        assert_eq!(
            parse_args(["dump-mir", "hello.finch", "--release"]).unwrap(),
            dump(DumpStage::Mir, true)
        );
        assert_eq!(
            parse_args(["dump-clif", "hello.finch"]).unwrap(),
            dump(DumpStage::Clif, false)
        );
        // The AST and the HIR have no release form.
        for stage in ["dump-ast", "dump-hir"] {
            let err = parse_args([stage, "hello.finch", "--release"]).unwrap_err();
            assert_eq!(
                err.message,
                format!("unknown option `--release` for `finchc {stage}`")
            );
        }
        assert_eq!(
            parse_args(["--version"]).unwrap(),
            Command::Version { verbose: false }
        );
        assert_eq!(
            parse_args(["-V", "--verbose"]).unwrap(),
            Command::Version { verbose: true }
        );
        parse_args(["--version", "--verbose", "extra"]).unwrap_err();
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
        // `finchc lint` and `finchc doctest` spell the option the same ways.
        for spelling in [
            &["--deny-warnings"][..],
            &["-D", "warnings"],
            &["-Dwarnings"],
        ] {
            let parsed = parse_args(["doctest"].iter().chain(spelling).copied()).unwrap();
            assert!(
                matches!(&parsed, Command::Doctest(args) if args.options.deny_warnings),
                "{spelling:?}"
            );
        }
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

    #[test]
    fn a_value_of_the_wrong_kind_names_the_option_and_what_it_expects() {
        let message = |args: &[&str]| parse_args(args.iter().copied()).unwrap_err().to_string();
        assert_eq!(
            message(&["test", "--jobs", "many"]),
            "option `--jobs` expects a positive integer"
        );
        assert_eq!(
            message(&["interpret", "--steps=0"]),
            "option `--steps` expects a positive integer"
        );
        assert_eq!(
            message(&["interpret", "--test", "--filter="]),
            "option `--filter` expects a test name or substring"
        );
        assert_eq!(
            message(&["test", "--repeat=0"]),
            "option `--repeat` expects a positive integer"
        );
    }

    #[test]
    fn interpret_reports_its_arguments_as_the_other_commands_do() {
        let message = |args: &[&str]| parse_args(args.iter().copied()).unwrap_err().to_string();
        assert_eq!(
            message(&["interpret", "--fast"]),
            "unknown option `--fast` for `finchc interpret`"
        );
        assert_eq!(
            message(&["interpret", "a.finch", "b.finch"]),
            "unexpected extra input path `b.finch` for `finchc interpret`\n\
             pass program arguments after `--`"
        );
        assert_eq!(
            message(&["interpret", "--filter", "x"]),
            "--filter requires --test"
        );
        assert_eq!(
            parse_args(["interpret", "--help"]).unwrap(),
            Command::Help(Some("interpret".to_string()))
        );
    }
}
