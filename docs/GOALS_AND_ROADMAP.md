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

## Roadmap

### Completed Milestones
- **PR-Ready Git Bridge:** Surgical `export_git` (with Rust inner-doc/attribute safety), dependency-closed `slice_pr`, and incremental `sync_from_git`.
- **Storage & Compiler Throughput:** Zstd blob compression, warm `tsgo --api` daemon, 3-tier Rust validator (warm `rust-analyzer` + direct `rustc` + Cargo), SQLite WAL `ReadPool`, `O(k)` FTS5 body grep and BM25 semantic/hybrid search, and `O(k)` delta-native split two-phase commits (`2.0 ms` Phase 2 median on 5,000 symbols, `162 KB` flat WAL vs `4.18 MB` full-snapshot write).
- **Polyglot Ecosystem (9 Adapters):** TypeScript 7 (`tsgo`), Rust (`adapters/rs`), Python 3 (`adapters/py`), PHP / Laravel 10–13 (`adapters/php` with universal route discovery, first-class method symbols, atomic PSR-4 bulk moves via `move_containers` / `plan_move_containers`, and bounded memory), 5 built-in pure-Rust adapters (Markdown / Cursor Rules `.md`/`.mdc` with downward link ratchet, CSS/Sass/Less, HTML/SVG/Blade, Config/YAML/TOML/JSON/Dockerfile/Makefile/Shell/GHA, and SQL), plus mtime manifest auto-refresh across PHP & TS adapters.
- **Networked Multi-Repo HTTPS/mTLS Server (`sace-server`):** Pure-Rust `rustls`/`ring` HTTPS/mTLS, scoped Bearer tokens & RBAC, durable lease-backed MCP + REST transactions, prototype branch MCP/REST tools (`create_branch`, `list_branches`, `delete_branch`), read-only lockfile-keyed external dependency index (`include_deps`, `read_dependency`), impact-scoped `run_tests` + `find_impacted_tests` + opt-in Cranelift/LLD flags, parallel `CompilerPool` two-phase commits, unified SSE `EventHub`, `O(k)` VM delta bundles, zero-downtime live reload, Prometheus `/metrics` with process RSS/CPU + A/B worktree-vs-`sace-server` bench harness (`--lang python`; `rust`/`ts` follow-up pending), and stdio-to-HTTPS `proxy` (verified with live HTTPS dogfood swarms and 60/60 50-client HTTPS stress runs).
- **Formal Verification & Tests:** 19 Quint models (375/375 checks, 122 planted bugs), 20 Lean 4 files (42 build jobs, zero `sorry`), and 564+ automated tests passing with zero Clippy warnings.

### Next Planned Work (Near-Term)
1. **Go language adapter ([#18](https://github.com/brytoncooper/sace/issues/18)):** Stdlib `go/parser` + `go/types` / `gopls` adapter for `.go` repositories.
2. **Lean 4 language adapter ([#8](https://github.com/brytoncooper/sace/issues/8)):** Symbol-level theorem/proof editing for `.lean` files with contract-preserving proof-body edits, incremental elaboration, and zero-`sorry` soundness gates.
3. **Quint language adapter ([#9](https://github.com/brytoncooper/sace/issues/9)):** Symbol-level spec editing for `.qnt` modules with Quint type/effect checking and `quint test` / simulator support.
4. **TLA+ language adapter ([#10](https://github.com/brytoncooper/sace/issues/10)):** Symbol-level operator/theorem editing for `.tla` + `.cfg` specs with SANY checking and TLC/Apalache hooks.
5. **Bench & WAL follow-ups ([#24](https://github.com/brytoncooper/sace/issues/24), [#28](https://github.com/brytoncooper/sace/issues/28)):** Add `--lang rust` and `--lang ts` modes to `scripts/worktree_vs_sace_bench.py`, and explore reducing SQLite per-commit delta WAL footprint below the current flat `~162 KB` ceiling.

### Longer-Term R&D Ideas
- **Virtual `sace://` IDE (`FileSystemProvider`) ([#5](https://github.com/brytoncooper/sace/issues/5)):** A thin VS Code / Cursor extension mounting a `sace-server` repo as virtual files and folders so human saves (`Cmd+S`) flow through the exact same `write_symbol -> validate -> commit` pipeline as AI agents, eliminating the disk-vs-DB sync gap.
- **In-memory `rustc_driver` daemon (Fast Rust Stage 2) ([#6](https://github.com/brytoncooper/sace/issues/6)):** Link `rustc_driver` directly with a virtual `FileLoader` backed by SACE SQLite/RAM snapshots (pinned nightly toolchain), eliminating `$TMPDIR` scratch mirrors and dropping Rust borrowck validation to ~5 to 20 ms.
- **Crate-free per-function Rust compilation (Fast Rust Stage 3) ([#7](https://github.com/brytoncooper/sace/issues/7)):** SQLite-indexed `(trait_id, self_type_head)` impl table, content-addressed macro-expansion cache, and per-function MIR-to-Cranelift object caching with fast incremental relinking (`lld` / `wild`) for sub-100 ms edit-to-test builds on large Rust monoliths.
