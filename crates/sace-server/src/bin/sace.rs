use std::process::ExitCode;
#[path = "../main.rs"]
mod legacy;
use sace_server::cli;

fn main() -> ExitCode {
    let args: Vec<_> = std::env::args().skip(1).collect();
    if args.first().is_some_and(|arg| arg == "server") {
        return legacy::main();
    }
    cli::entry(&args)
}
