use std::process::ExitCode;

fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    match args.next().as_deref() {
        Some("--version" | "-V") => {
            println!("{}", finchc::version_string());
            ExitCode::SUCCESS
        }
        Some("--help" | "-h") | None => {
            println!("{}", finchc::version_string());
            println!("Usage: finchc <build|run|check|test|new|init> [options]");
            ExitCode::SUCCESS
        }
        Some(cmd) => {
            eprintln!("error: subcommand `{cmd}` is not yet implemented");
            ExitCode::FAILURE
        }
    }
}
