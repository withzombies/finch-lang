//! `finch-lsp` stdio Language Server Protocol binary for Finch.

use std::env;
use std::io::{self, BufReader, BufWriter};
use std::process::ExitCode;

use finch_lsp::{SERVER_NAME, SERVER_VERSION, Server};

fn print_help() {
    println!(
        "{SERVER_NAME} {SERVER_VERSION} — Language Server Protocol server for Finch\n\n\
         USAGE:\n\
         \x20   {SERVER_NAME} [OPTIONS]\n\n\
         OPTIONS:\n\
         \x20   --stdio       Run LSP JSON-RPC server over stdin/stdout (default)\n\
         \x20   -V, --version Print version information and exit\n\
         \x20   -h, --help    Print help information and exit"
    );
}

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    for arg in &args {
        match arg.as_str() {
            "-h" | "--help" => {
                print_help();
                return ExitCode::SUCCESS;
            }
            "-V" | "--version" => {
                println!("{SERVER_NAME} {SERVER_VERSION}");
                return ExitCode::SUCCESS;
            }
            "--stdio" => {}
            other => {
                eprintln!("{SERVER_NAME}: unrecognized option `{other}` (use `--help`)");
                return ExitCode::from(2);
            }
        }
    }

    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut reader = BufReader::new(stdin.lock());
    let mut writer = BufWriter::new(stdout.lock());

    let mut server = Server::new();
    let status = server.run(&mut reader, &mut writer);
    ExitCode::from(status.exit_code() as u8)
}
