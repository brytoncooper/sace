//! `sace-server` CLI binary (`serve`, `token`, `repo`, `proxy`, `apply-delta`).

use std::process::ExitCode;

fn main() -> ExitCode {
    sace_server::server_cli::run_server_cli()
}
