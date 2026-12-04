//! `sgp`: the native Symbol Graph Protocol terminal client (#293). See `sgp --help`.

use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    sace_server::cli::sgp_cli::sgp_entry(&args)
}
