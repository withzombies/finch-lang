use std::io::IsTerminal;
use std::path::PathBuf;
use std::process::ExitCode;

use finch_diagnostics::DiagnosticEmitter;
use finchc::cli::{Command, parse_args, render_help};
use finchc::doctest::{DoctestOptions, run_doctests, run_mdbook_preprocessor};
use finchc::driver::{
    DriverError, build, check, dump_ast, dump_clif, dump_hir, dump_mir, lint, run_interactive,
    test_interactive,
};
use finchc::scaffold::{create_new_package, init_existing_package};
use finchc::{ColorMode, version_string};

fn main() -> ExitCode {
    let color = if std::io::stderr().is_terminal() {
        ColorMode::Ansi
    } else {
        ColorMode::Plain
    };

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
        Command::Version => {
            println!("{}", version_string());
            Ok(0)
        }
        Command::Help(topic) => {
            println!("{}", render_help(topic.as_deref()));
            Ok(0)
        }
        Command::Check(args) => {
            let outcome = check(&args)?;
            finchc::driver::report_warnings(&outcome.sema, color);
            eprintln!(
                "checked `{}` ({})",
                outcome.package_name,
                outcome.target.canonical_triple()
            );
            Ok(0)
        }
        Command::Lint(args) => {
            let outcome = lint(&args)?;
            if !outcome.diagnostics.is_empty() {
                let rendered = DiagnosticEmitter::new(&outcome.source_map, color)
                    .render_bag(&outcome.diagnostics);
                eprint!("{rendered}");
                if !rendered.ends_with('\n') {
                    eprintln!();
                }
            }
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
            let outcome = build(&args, false)?;
            eprintln!(
                "built `{}` ({})",
                outcome.linked.output_path.display(),
                outcome.target.canonical_triple()
            );
            Ok(0)
        }
        Command::Interpret(args) => Ok(finchc::interpret::execute(&args, color)? as u8),
        Command::Run(args) => {
            let code = run_interactive(&args)?;
            Ok(u8::try_from(code).unwrap_or(1))
        }
        Command::Test(args) => {
            let code = test_interactive(&args)?;
            Ok(u8::try_from(code).unwrap_or(1))
        }
        Command::Doctest(args) => {
            if args.mdbook_preprocessor {
                if args.mdbook_supports_renderer.is_some() {
                    return Ok(0);
                }
                return run_mdbook_preprocessor(args.target.as_deref(), args.release, color);
            }
            let report = run_doctests(
                &DoctestOptions {
                    path: args.path,
                    run: args.run,
                    release: args.release,
                    runtime_lib: args.runtime_lib,
                    target: args.target,
                    filter: args.filter,
                },
                color,
            )?;
            print!("{}", report.render());
            if report.all_passed() { Ok(0) } else { Ok(1) }
        }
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
        Command::DumpAst(args) => {
            let out = dump_ast(&args)?;
            print!("{out}");
            Ok(0)
        }
        Command::DumpHir(args) => {
            let out = dump_hir(&args)?;
            print!("{out}");
            Ok(0)
        }
        Command::DumpMir(args) => {
            let out = dump_mir(&args)?;
            print!("{out}");
            Ok(0)
        }
        Command::DumpClif(args) => {
            let out = dump_clif(&args)?;
            print!("{out}");
            Ok(0)
        }
    }
}
