//! `finch` — Cargo-style Finch package manager, workspace builder, test runner,
//! formatter, and developer CLI.

use std::env;
use std::io::IsTerminal;
use std::process::ExitCode;

use finch_diagnostics::ColorMode;
use finch_pkg::{execute_command, parse_args};

fn main() -> ExitCode {
    let color = if std::io::stderr().is_terminal() && env::var_os("NO_COLOR").is_none() {
        ColorMode::Ansi
    } else {
        ColorMode::Plain
    };

    let cmd = match parse_args(env::args().skip(1)) {
        Ok(c) => c,
        Err(err) => {
            eprintln!("error: {err}");
            return ExitCode::from(2);
        }
    };

    let cwd = match env::current_dir() {
        Ok(dir) => dir,
        Err(err) => {
            eprintln!("error: failed to determine current working directory: {err}");
            return ExitCode::from(1);
        }
    };

    match execute_command(cmd, &cwd, color) {
        Ok(code) => ExitCode::from((code & 0xff) as u8),
        Err(err) => {
            eprint!("{}", err.render(color));
            ExitCode::from(1)
        }
    }
}
