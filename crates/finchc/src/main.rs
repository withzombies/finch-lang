use std::path::PathBuf;
use std::process::ExitCode;

use finch_diagnostics::DiagnosticEmitter;
use finchc::cli::{Command, parse_args, render_help};
use finchc::driver::{DriverError, build, check, dump, lint, run_interactive, test_interactive};
use finchc::scaffold::{create_new_package, init_existing_package};
use finchc::{ColorMode, version_string};

fn main() -> ExitCode {
    let color = ColorMode::for_stderr();

    let cmd = match parse_args(std::env::args().skip(1)) {
        Ok(cmd) => cmd,
        Err(err) => {
            eprint!("{}", DriverError::Cli(err).render(color));
            return ExitCode::FAILURE;
        }
    };

    match dispatch(cmd, color) {
        Ok(code) => ExitCode::from(code),
        Err(err) => {
            eprint!("{}", err.render(color));
            ExitCode::FAILURE
        }
    }
}

fn dispatch(cmd: Command, color: ColorMode) -> Result<u8, DriverError> {
    match cmd {
        Command::Version { verbose } => {
            println!("{}", version_string());
            if verbose {
                println!("runtime sources: {}", finchc::RUNTIME_SOURCES);
            }
            Ok(0)
        }
        Command::Help(topic) => {
            println!("{}", render_help(topic.as_deref()));
            Ok(0)
        }
        Command::Check(args) => {
            let outcome = check(&args)?;
            finchc::driver::report_warnings(&outcome.sema, color);
            eprintln!("checked `{}` ({})", outcome.package_name, outcome.target);
            Ok(0)
        }
        Command::Lint(args) if args.list => {
            print!("{}", finch_lint::format_catalog());
            Ok(0)
        }
        Command::Lint(args) => {
            let outcome = lint(&args)?;
            eprint!("{}", outcome.edits);
            DiagnosticEmitter::new(&outcome.source_map, color).eprint_bag(&outcome.diagnostics);
            eprintln!(
                "{}",
                finch_lint::format_summary("finchc lint", outcome.warning_count)
            );
            if args.deny_warnings && outcome.warning_count > 0 {
                Ok(1)
            } else {
                Ok(0)
            }
        }
        Command::Build(args) => {
            let outcome = build(&args, false, color)?;
            eprintln!(
                "built `{}` ({})",
                outcome.linked.output_path.display(),
                outcome.target
            );
            Ok(0)
        }
        Command::Interpret(args) => Ok(finchc::interpret::execute(&args, color)? as u8),
        Command::Run(args) => {
            let code = run_interactive(&args, color)?;
            Ok(u8::try_from(code).unwrap_or(1))
        }
        Command::Test(args) => {
            let code = test_interactive(&args, color)?;
            Ok(u8::try_from(code).unwrap_or(1))
        }
        Command::Doctest(args) => Ok(args.execute(color)?),
        Command::New(args) => {
            let outcome = create_new_package(&args.dir, args.name.as_deref())?;
            println!(
                "created Finch package `{}` at `{}`",
                outcome.package_name,
                outcome.root_dir.display()
            );
            Ok(0)
        }
        Command::Init(args) => {
            let dir = args.dir.unwrap_or_else(|| PathBuf::from("."));
            let outcome = init_existing_package(&dir, args.name.as_deref())?;
            println!(
                "initialized Finch package `{}` in `{}`",
                outcome.package_name,
                outcome.root_dir.display()
            );
            Ok(0)
        }
        Command::Dump { stage, args } => {
            print!("{}", dump(stage, &args)?);
            Ok(0)
        }
    }
}
