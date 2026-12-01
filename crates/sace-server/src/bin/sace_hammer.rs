//! `sace-hammer`: zero-LLM synthetic load and chaos harness for a live `sace-server` (issue #110).
//!
//! A thin CLI over [`sace_server::hammer`]: parse the flags, run every virtual agent on a
//! multi-threaded Tokio runtime, print the scorecard (or `--json`) and exit 0 on PASS, 1 on
//! FAIL, 2 on a usage error.

use sace_server::hammer::{parse_args, run_hammer, usage};
use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|arg| arg == "-h" || arg == "--help") {
        println!("{}", usage());
        return ExitCode::SUCCESS;
    }
    let config = match parse_args(args, std::env::var("SACE_TOKEN").ok()) {
        Ok(config) => config,
        Err(e) => {
            eprintln!("sace-hammer: {e}\n\n{}", usage());
            return ExitCode::from(2);
        }
    };
    let json = config.json;
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(e) => {
            eprintln!("sace-hammer: starting the Tokio runtime failed: {e}");
            return ExitCode::from(2);
        }
    };
    let report = runtime.block_on(run_hammer(config));
    if json {
        println!("{}", report.to_json());
    } else {
        print!("{}", report.render_scorecard());
    }
    if report.passed() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}
