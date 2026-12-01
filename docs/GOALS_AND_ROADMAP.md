# Goals, Outcomes, and Roadmap

## Core Goals

1. **Language-agnostic symbol DAG.** Store code from any language inside one uniform content-addressed MVCC graph. Keep all language parsing, resolution, typechecking, and formatting behind the 7-method `LanguageAdapter` protocol.
2. **Safe concurrency for agent swarms.** Let dozens of AI agents edit symbols in the same file at the same time. Catch signature skew, scope collisions, multi-dependency conflicts, and container ordering skew before a commit lands.
3. **Arbitrary N-way causal merges.** Merge 2, 3, 6, or N branches with causal dominance and orthogonal body/metadata merging, independent of merge order.
4. **Bounded RAM and O(k) storage.** Keep server memory bounded regardless of repository size or commit depth. Write only the `k` changed symbols per commit, and reclaim dead snapshots and blobs through exact GC.
5. **Fast formal verification.** Verify protocol safety with exhaustive Quint models that finish in seconds and unbounded Lean 4 proofs with zero `sorry`. Pair every protocol guard with a planted bug that breaks an invariant.
6. **Zero lock-in Git compatibility.** Project snapshots one-way to standard files and Git branches so human reviewers work in normal pull requests.

## Non-Goals

- **Two-way file synchronization.** Flat files are generated output. Two-way syncing reintroduces heuristic identity matching on every edit.
- **TypeScript logic in the Rust core (`sace-model`, `sace-engine`).** TypeScript is Adapter #1 for MVP validation. The Rust core and MCP server stay language-agnostic.
- **CI and test policy inside the core.** Test selection, coverage maps, `green` ref promotion, and auto-revert policies belong in an external consumer layer (archived in `models/parked/green.qnt`).

## Measured Outcomes

### Formal Verification Gate
- **Quint (`models/`):** 375/375 checks pass across 19 models (including `commit`, `merge`, `gc`, `warnings`, `memory`, `sync`, `delta`, `network_tx_server`, `delta_and_readpool`, `adapter_promotion`, and `polyglot`). All 122 planted bugs trigger expected invariant violations.
- **Lean 4 (`proofs/`):** 42 build jobs across 20 `.lean` files pass in ~3 seconds with zero `sorry` and only standard axioms (`propext`, `Quot.sound`, `Classical.choice`). Proofs cover arbitrary agent counts, arbitrary branch counts, arbitrary graph sizes, and any adapter satisfying the locality and impact axioms.

### Bugs Caught Before Production
1. **Multi-dependency interaction skew (caught by Lean 4):** When untouched caller `g` calls both `f()` and `k()`, Phase 2 must verify outgoing dependencies of Phase-1-checked impacted callers too, not only the written symbols. Fixed in spec, Lean 4 proof, `crates/sace-engine/src/commit.rs`, and a dedicated regression test.
2. **Delta-parent GC corruption (caught while modeling `models/delta.qnt`):** Naive root-only GC deletes base or parent snapshots still needed by a live delta chain. Fixed by marking the reflexive-transitive delta-parent closure and compacting `HEAD` in-place during `gc_sweep()`.
3. **Fail-open `tsgo` config error (caught on real monorepo test):** TypeScript 7 removed `baseUrl` (`TS5102`). Non-file config diagnostics initially slipped past the file-line parser and returned `[]`. Fixed to strip `baseUrl`, keep `@types/node`, and fail closed on any config, global, or unrecognized compiler error.
4. **O(N) RAM and commit latency on 315k symbols (caught on a 61k-file Nx monorepo benchmark):** Materializing full snapshots per commit spiked RAM to `5.96 GiB` and commits to `11.5 s`. Replaced with O(k) delta commits, FTS5 trigram search, covering reverse-edge indexes, and dependency-closure slicing.

### Production Monorepo Benchmark (61,477-file Nx monorepo / 315,757 symbols)
| Operation | Before Optimization | After Optimization | Gain |
|---|---|---|---|
| `search_symbols` (315,757 symbols) | `~100 ms` | `0.78 ms` to `0.98 ms` | ~125x faster |
| `list_containers` (61,477 files) | `~40 ms` | `1.85 ms` to `10.98 ms` | 4x to 20x faster |
| Concurrent `commit()` with live `tsgo` | `11,521 ms` / `9,975 ms` | `125.7 ms` / `309.5 ms` | 32x to 92x faster |
| Post-commit `sace-mcp` RAM (RSS) | `5,959.50 MiB` | `45.38 MiB` | 131x less RAM |
| Disk growth across 2 commits | `~280 MiB` | `~0 KiB` (O(k) delta) | >10,000x less write |



### Historical Benchmarks

These measurements come from the workloads listed below. Current runs depend on the repository, toolchain, and hardware.

| Workload | Measured result |
|---|---|
| Worth Rust workspace (39,101 Rust files, 172 MB) | 41 s adapter import, 77 s end-to-end import, 4.2 ms cold boot, 44 ms warm write, 49 ms rebase, 9.2 ms surgical export |
| Warm Rust validation (fixture / `sace-engine`) | 1 ms / 12 ms with warm `rust-analyzer`, 20 ms / 60 ms with direct `rustc` |
| Five-agent TypeScript test with warm `tsgo` and SQLite | 668 commits/s, 1.9 ms p50, 7.3 ms p95, 36.9 MiB RSS across five servers |
| Surgical export (10,000 files, 50,000 symbols, two edits) | 132.5 ms for full snapshot projection, 1.6 ms for the history-based MCP export |
| Staged test overlay (7,100 files, 612 MiB of large blobs) | 52 ms to prepare, with less than 1 KiB copied |

## Roadmap



### v0.1-alpha

- Make SACE and Worth usable as a daily self-hosted loop with one-command setup, `sace up`, multi-machine `share` and `join`, automatic GitHub sync, and `sace pr`.
- Start with a lean default MCP tool list and core Rust, TypeScript, Python, Quint, config, Markdown, HTML, CSS, and text adapters. Add Lean 4 editing and lossless passthrough for other files.
- Deliver Fast Rust stage 1 with snapshot-based validation and persistent incremental mirrors. The Rust adapter uses warm `rust-analyzer` for quick feedback and `rustc` or Cargo for compiler validation of edited symbols and their affected callers. Cover nested workspaces, Windows paths, and surgical export with CRLF checkouts.
- Provide a simple live status page for repos, sync, and server load.



### v0.5-beta

- Publish prebuilt macOS, Linux, and Windows binaries and verified adapter bundles.
- Deliver Fast Rust stage 2 with a long-lived `rustc_driver` and a proc-macro expansion cache.
- Add protected paths and opt-in path ACLs. Harden the merge and GC proofs and run repeatable 50-agent soak tests.



### v1.0.0

- Deliver Fast Rust stage 3 with per-function compilation, cached trait and macro data, and Cranelift code generation.
- Publish stable SQLite migration, LanguageAdapter, MCP, and REST contracts.
- Sign releases, publish provenance, and complete the security audit.



### Backlog

The experimental Go, PHP, Swift, SFC, HCL, and SQL adapters remain available for opt-in use. Broader adapter support, a full review UI, the virtual `sace://` IDE, distributed sync, and horizontal workers for larger fleets are post-1.0 work.
