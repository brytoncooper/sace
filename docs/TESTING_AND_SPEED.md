# Testing and Build Speed

Run the cheapest check that can catch your mistake first, and only escalate when it passes.
The tiers below run from seconds to hours. Each tier assumes the one before it is green.

| Tier | When | Tools | Typical cost |
|---|---|---|---|
| 0 | every save | `cargo check`, `sccache` | seconds |
| 1 | before every commit | `cargo nextest`, strict `clippy`, `insta`, Lean 4 | under a minute |
| 2 | when a protocol or the crate graph changes | Quint models (TLC) | seconds per model |
| 3 | nightly / before a release | `cargo-mutants`, `cargo-fuzz`, Miri | minutes to hours |

## Tier 0 — compile feedback

```bash
cargo check -p sace-engine            # one crate + its deps, nothing downstream
cargo check --workspace --all-targets # everything, including tests
```

Cache compiler output across worktrees and branches with `sccache`:

```bash
cargo install sccache --locked
export RUSTC_WRAPPER=sccache          # add to your shell profile
sccache --show-stats
```

Worktrees share nothing under `target/`, so without `sccache` every new SACE worktree starts
from a cold build.

## Tier 1 — the commit gate

```bash
cargo nextest run --workspace --profile fast   # pure core only, skips process-level E2E
cargo nextest run --workspace                  # everything
cargo clippy --workspace --all-targets -- -D warnings
cd proofs && lake build                        # all Lean proofs, zero sorry
```

`.config/nextest.toml` defines three profiles:

- **`default`**: fail fast, 60 s slow-timeout (a test is killed after 2 periods). Tests that
  spawn `node` / `tsgo` / `python3` or measure latency join the `process-e2e` group (max 2 at a
  time, 120 s period), so a subprocess storm can't skew latency assertions.
- **`fast`**: excludes the `process-e2e` tests and uses a 10 s slow-timeout. Use it as the
  inner loop. On the current tree it runs 14 tests in about 1.5 s.
- **`ci`**: never fails fast, prints failures immediately and again at the end, and writes
  `target/nextest/ci/junit.xml`.

No profile retries tests. SACE's tests are deterministic (seeded SplitMix64, `BTreeMap`
everywhere), so a test that only passes on retry is a bug.

**`insta`** is the intended tool for snapshot assertions on exported source files and MCP
responses (`cargo insta test`, then `cargo insta review`). It is not a dependency yet. Add it
to the crate that owns the snapshot, not to the workspace.

## Tier 2 — exhaustive models

```bash
cd models && npm ci && ./check.sh all
```

Every model has a `*_real` module that must pass and planted-bug modules that must fail
(`[violation]`). A model change without a planted bug that it catches is not finished.

`models/workspace_dag.qnt` models the Rust workspace itself (see below). It is not wired into
`check.sh` yet. Run it directly:

```bash
cd models
npx quint verify workspace_dag.qnt --main dag_real --invariants invAll --backend tlc
npx quint verify workspace_dag.qnt --main dag_bug_cycle --invariants invAcyclicDag --backend tlc
npx quint verify workspace_dag.qnt --main dag_bug_pure_imports_io --invariants invPureBoundary --backend tlc
npx quint verify workspace_dag.qnt --main dag_bug_skip_downstream_on_contract_break --invariants invIncrementalCheckSound --backend tlc
npx quint verify workspace_dag.qnt --main dag_bug_tests_edited_only --invariants invImpactTestsSound --backend tlc
```

## Tier 3 — adversarial testing

**Mutation testing** checks that the tests actually catch changed behaviour. cargo-mutants only
auto-loads `.cargo/mutants.toml`, so pass the root config explicitly:

```bash
cargo install cargo-mutants --locked
cargo mutants --config mutants.toml --list                     # preview, no builds
cargo mutants --config mutants.toml -j 4                       # full run
cargo mutants --config mutants.toml --in-diff <(git diff main) # only lines you changed
cargo mutants --config mutants.toml --re 'warnings.rs'         # one file (-f does not narrow
                                                               # below the config's globs)
```

`mutants.toml` examines only the pure core (`sace-model`, `sace-engine`, and `sace-core`
until the crate split lands). It excludes tests, benches, `main.rs`, `xtask/`, `fuzz/`, and
`Debug`/`Display` impls. Each mutant runs the whole workspace's nextest `fast` profile
(`test_workspace = true`), because most core tests live in `sace-sim`. It gets 3× the baseline
timeout. Expect about 10 s per mutant. A file-sized `--re` slice takes minutes. The full core
(about 700 mutants) is a nightly job.

A mutant that survives `fast` may still be caught by the E2E tests. Before you count survivors,
rerun them with the full suite: remove `additional_cargo_test_args` locally, or use a copy of the
config without it. A mutant that
survives the full suite means a missing test or dead code. Fix one or the other; don't add the
mutant to an exclusion list.

**Fuzzing** covers the two untrusted-input decoders: JSON-RPC line framing and the zstd blob
codec. See [`fuzz/README.md`](../fuzz/README.md):

```bash
cargo +nightly fuzz run fuzz_jsonrpc_framing -- -max_total_time=300
cargo +nightly fuzz run fuzz_zstd_blob_decode -- -max_total_time=300 -malloc_limit_mb=2048
```

**Miri** detects undefined behaviour in the pure crates and the `unsafe` code inside their
dependencies (`serde_json`, `sha2`). It can't run SQLite FFI, subprocesses, or the
filesystem, so run it on the pure crates only:

```bash
rustup +nightly component add miri
cargo +nightly miri test -p sace-model -p sace-engine
```

## Why the crate graph keeps builds fast, and why that is safe

The workspace is split so that the hot core is small and I/O lives at the leaves:

```text
sace-model ← sace-engine ← { sace-store-sqlite, sace-adapter-stdio, sace-git } ← sace-mcp ← sace-sim
   (pure)       (pure)          (rusqlite)         (subprocess)       (git, fs)
```

`sace-sim` reaches store/adapter/git/mcp through dev-dependencies. The model treats a
dev-dependency as an edge, because test builds link it.

Three properties are checked exhaustively on this exact graph in `models/workspace_dag.qnt` and
proven for **any** graph and **any** test suite in `proofs/SACE/WorkspaceDag.lean`:

1. **Purity boundary** (`invPureBoundary`, `pure_boundary_transitive`). Pure crates depend only
   on pure crates and use no I/O, SQLite, subprocess, wall-clock, or `HashMap`, so nothing in
   their dependency cone can either. Engine tests stay fast and replayable because they *cannot*
   touch a disk or a clock.
2. **Contract-preserving edits need a single-crate check**
   (`invIncrementalCheckSound`, `contract_unchanged_single_crate_sound`). Both assume that
   whether a crate compiles depends only on its own code and its direct dependencies' public
   contracts. Under that assumption, if you edit crate `C` without changing its public
   contract, `cargo check -p C` alone shows the whole workspace still compiles.
3. **Contract changes need the reverse-impact closure**
   (`reverse_impact_check_sound`, `impact_scoped_test_selection_sound`). If `C`'s contract
   changes, check `C` and every crate that transitively depends on it. Every test that can fail
   after an edit to `C` is homed in that same set, so running those tests catches everything a
   full run catches. Tests observe behaviour, not just contracts, so test selection always uses
   the closure, even when the contract is unchanged.

Reverse-impact closure per crate, from the graph above:

| Edited crate | Crates to check / test |
|---|---|
| `sace-model` | all 7 |
| `sace-engine` | all except `sace-model` |
| `sace-store-sqlite` | `sace-store-sqlite`, `sace-mcp`, `sace-sim` |
| `sace-adapter-stdio` | `sace-adapter-stdio`, `sace-mcp`, `sace-sim` |
| `sace-git` | `sace-git`, `sace-mcp`, `sace-sim` |
| `sace-mcp` | `sace-mcp`, `sace-sim` |
| `sace-sim` | `sace-sim` |

```bash
# Edited sace-git, public API unchanged: check one crate, test the closure.
cargo check -p sace-git
cargo nextest run -p sace-git -p sace-mcp -p sace-sim
```

**Limits.** Rule 2 is only as good as your claim that the public contract didn't change. When
in doubt, use rule 3. The graph in `workspace_dag.qnt` is a hand-written copy of the crates'
`Cargo.toml` files and can drift. Update it, and rerun the model, in the same commit that
changes a `[dependencies]` or `[dev-dependencies]` table. The `sace-model` / `sace-engine`
names refer to the 7-crate split. Until that lands, the workspace still has the single
`sace-core` crate.

## A/B benchmark: git worktrees vs. one `sace-server`

[LLM-agent A/B baseline (2026-12-02)](evals/2026-12-02-ab-eval-baseline.md) records the two-agent run
across four fixtures, with correctness, cost, and tool telemetry for both tracks.
It also outlines the single-agent parity target and the axum and Hono benchmark plan.

[`scripts/worktree_vs_sace_bench.py`](../scripts/worktree_vs_sace_bench.py) runs the same
N-agent workload two ways in a temp dir and prints a side-by-side Markdown table. Each agent
rewrites its own function in a shared `shared.py`, adds an isolated `agents/agent_<i>.py`, runs
the same syntax check and unit tests, and lands one commit.

- **Git worktrees:** one `git worktree add` per agent, edit, check and commit on the agent
  branch, then merge the branches into `main` one at a time. A conflicting merge is aborted and
  the agent redoes its edit on the new `main`.
- **`sace-server`:** one server (`--insecure-http`, bounded `--workers`) imports the repo once.
  The agents work concurrently over HTTP MCP: `begin_tx`, `write_symbol`, `create_container`,
  `create_symbol`, `run_tests` and `commit`. A refused commit is retried after `rebase_tx`.

```bash
cargo build --release -p sace-server
python3 scripts/worktree_vs_sace_bench.py --quick                  # N=3,5 smoke run
python3 scripts/worktree_vs_sace_bench.py --agents 4 --quick --build
python3 scripts/worktree_vs_sace_bench.py --agents 5,10,20 --repo-files 400 \
    --json-out bench.json --md-out bench.md
```

A sampler thread records the whole bench process tree once a second: RSS, CPU %, cumulative
CPU-seconds, system memory pressure (macOS `memory_pressure`, Linux `MemAvailable`) and the disk
used by each track (repo, `.git` and worktrees, or repo, SACE data dir and `run_tests` scratch).
Total CPU-seconds come from `getrusage`, so short-lived `git` and `python3` processes that a
1 second sample misses still count; the sampler's own cost is subtracted. Sub-second runs get
only two samples, so read their peak RAM as a floor and use bigger `--repo-files` or `--agents`
for stable numbers. `--json-out` keeps every sample. The script exits non-zero when a track
lands fewer than N commits, a check fails, or no sample was taken. Only `--lang python` runs
today; `rust` and `ts` exit with an error.

### Server RSS and CPU on `GET /metrics`

`sace-server` exports its own footprint next to the request counters
([`metrics.rs`](../crates/sace-server/src/metrics.rs)):

| Metric | Type | Meaning |
|---|---|---|
| `sace_process_rss_bytes` | gauge | Resident set size of the server process, in bytes. |
| `sace_process_cpu_seconds_total` | counter | User + system CPU time of the server process, in seconds. |

```bash
curl -s --cacert tls/ca.pem https://127.0.0.1:8443/metrics | grep '^sace_process_'
```

Both values are sampled only when `/metrics` is scraped, on a blocking thread and at most once
a second, so request paths pay nothing. Linux reads `VmRSS` from `/proc/self/status` and
`utime + stime` from `/proc/self/stat`; other platforms run `ps -o rss=,cputime=`. No `unsafe`
code is involved. If sampling fails, the last good values stay (zero before the first sample),
so the counter never goes backwards. The A/B bench scrapes both metrics every second and
reports them for the `sace-server` track.

## Impact-scoped `run_tests` and fast Rust link/codegen

Two MCP controls cut test turnaround on edited symbols without changing default test runs:

- **`find_impacted_tests`** (`Role::Read`): given `tx_id` or `changed_symbols`, walks the reverse
  caller graph (`crates/sace-engine/src/impact.rs`) and returns impacted test symbols, suggested
  filter flags (`cargo`, `pytest`, `node --test`, `phpunit`), and `fallback_to_full` whenever
  narrowing is unsafe (macro edits, `build.rs`, manifest changes, unresolved edges, BFS cap, or
  cross-crate `pub` edits).
- **`run_tests(..., impacted_only: true)`**: automatically filters supported test commands
  (`cargo test`, `pytest`, `node --test`, `phpunit`) to only the impacted tests, falling back to
  the full command whenever `fallback_to_full` is true.

For faster Rust test builds inside `run_tests`, two opt-in environment variables are supported
(both off by default):

```bash
# Faster linker (accepts lld, mold, or wild):
SACE_RS_FAST_LINK=lld

# Faster debug codegen on nightly toolchains (rustup component add rustc-codegen-cranelift-preview):
SACE_RS_CODEGEN_BACKEND=cranelift
```

Every `run_tests` command also runs with a bounded CPU footprint, so several agents' concurrent
test builds do not starve the machine:

- `CARGO_BUILD_JOBS` is set for the child. The caller's own value (the run's `env`, else the
  server's environment) is kept verbatim; otherwise `SACE_CARGO_JOBS`, otherwise a third of the
  cores clamped to 2–6.
- The command is started through `/usr/bin/nice -n $SACE_BUILD_NICE` (default 10, `0` disables
  it). `nice` execs in place, so exit codes, output and the process-group kill on timeout are
  unchanged. It is skipped when `/usr/bin/nice` is missing or the command does not resolve, so a
  missing binary still fails to spawn. No QoS / `taskpolicy` class is used, so Apple Silicon keeps
  the work on performance cores.
- The Rust adapter's validation builds follow the same `SACE_CARGO_JOBS` / `SACE_BUILD_NICE`
  rules (`adapters/rs/README.md`).
