//! The ONE consolidated integration-test binary for the SACE workspace.
//!
//! Every integration suite is a module of this crate, so Cargo compiles and links a single test
//! executable instead of one per file (the dominant cost of `cargo test` on this workspace).
//! Add new suites as `mod <name>;` here, never as new files directly under `tests/`.
//!
//! The only other integration-test binary in the workspace is `sace-mcp/tests/mcp_stdio_e2e.rs`,
//! which must live in `sace-mcp` because it drives the real binary via `CARGO_BIN_EXE_sace-mcp`.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "test-crate helpers (not only #[test] fns) abort on setup failure by design; \
              clippy.toml's allow-*-in-tests only covers #[test]/#[cfg(test)] items"
)]

mod authoring_and_tests_e2e;
mod bridges_e2e;
mod dst_and_proptest;
mod extract_soundness_e2e;
mod git_bridge_e2e;
mod graph_audit_e2e;
mod http_bridge_e2e;
mod incremental_sync_e2e;
mod polyglot_and_fts_e2e;
mod py_adapter_e2e;
mod rs_adapter_e2e;
mod scale_and_discovery_e2e;
mod storage_and_tsgo_bench;
mod swarm_e2e;
mod ts_adapter_e2e;
mod ws2_corpus;

use std::sync::atomic::{AtomicU64, Ordering};

/// Process-unique scratch suffix (`<pid>_<n>`): deterministic and collision-free across the
/// parallel tests of this single binary, with no clock read.
pub(crate) fn unique_suffix() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    format!(
        "{}_{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}

/// Benchmark-only timer: the ONE place the integration tests read a clock (latency numbers are
/// printed, never asserted on, so determinism of the suites is unaffected).
pub(crate) fn bench_timer() -> std::time::Instant {
    #[expect(
        clippy::disallowed_methods,
        reason = "benchmark wall-time measurement; never feeds engine state or assertions"
    )]
    std::time::Instant::now()
}
