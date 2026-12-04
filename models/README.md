# Quint Formal Models (`models/`)

Fast exhaustive TLC models and planted-bug mutation checks for every core SACE protocol invariant.

## Run

```bash
cd models
npm install
./check.sh all        # Run all 18 models (347/347 checks)
./check.sh dpool      # Run a single model: gc, memory, sync, delta, slice, extract, dag, rust, authoring, polyglot, scale, rscale, fidelity, ntx, dpool, merge, commit, warnings
```

## Models

| File | Scope | Checks |
|---|---|---|
| `commit.qnt` | Language-agnostic 2PC, containers, `move_symbol`, namespaces, parent-aware scope keys (#278), `rebase_tx`, derived contracts, ordering, sound vs dynamic adapters | 25/25 (15 planted bugs) |
| `merge.qnt` | Arbitrary N-way causal DAG merge, criss-cross dominance, orthogonal body/metadata merge, order-independence, idempotence | 8/8 (3 planted bugs) |
| `gc.qnt` | Snapshot pinning, two-step `rebase_tx`, named refs and guarded `delete_ref` (refuses `main` and refs with an open tx) vs offline mark-and-sweep GC; deleted-branch heads reclaimable unless still live | 8/8 (4 planted bugs) |
| `warnings.qnt` | Piggybacked stale-contract cursor delivery, overflow bounds, no duplicates | 4/4 (3 planted bugs) |
| `memory.qnt` | Bounded LRU cache, handle-only transactions, O(k) blob allocation, safe eviction, exact GC | 6/6 (4 planted bugs) |
| `sync.qnt` | Dependency-closure slicing, warm `tsgo` overlay coherence, overlay mutex, fail-closed compiler errors, atomic export | 7/7 (5 planted bugs) |
| `delta.qnt` | O(k) delta-snapshot chains, materialized `head_symbols` and `head_edges` coherence, base compaction, delta-parent GC closure, deletable branch ref (no eager purge on `delete_ref`) | 8/8 (5 planted bugs) |
| `slice.qnt` | PR-ready Git bridge: dependency-closed stacked PR slices (transitive closure), stack partition completeness and order, surgical export preserving untouched code | 5/5 (3 planted bugs) |
| `extract.qnt` | Automatic `refs` and `contract` re-extraction on every staged body write, preventing silent call/signature skew | 7/7 (2 planted bugs) |
| `workspace_dag.qnt` | Self-verifying workspace crate DAG: acyclicity, pure-core I/O boundary, contract-preserving single-crate checks, impact-scoped test selection | 10/10 (4 planted bugs) |
| `rust_validator.qnt` | 3-tier Rust incremental validator: warm `rust-analyzer` filter, direct `rustc` flag coherence, borrowck soundness, fail-closed faults, bounded VFS/RSS | 18/18 (6 planted bugs) |
| `authoring.qnt` | Full authoring lifecycle (`create_container`, `create_symbol`, `delete_container`, `update_container_imports`, commutative `members`) and sandboxed `run_tests` pin/isolation safety | 25/25 (6 planted bugs) |
| `polyglot.qnt` | Multi-language `RouterAdapter` fail-closed dispatch, `CrossLangContract` soundness & Phase 2 races, and `O(k)` incremental body FTS5 coherence | 23/23 (7 planted bugs) |
| `scale_and_discovery.qnt` | Cycle-safe barrel re-exports + explicit `Unresolved` edges, atomic refactoring `rename_symbol`, sparse overlay sandbox isolation & parity, `O(k)` BM25 search index coherence, grouped `O(S)` surgical export | 20/20 (6 planted bugs) |
| `rust_scale_and_safety.qnt` | Grouped `CrateIndex` + cycle-safe glob resolution (`visits <= |M|`), per-file multi-workspace Cargo routing, mirror `+x` bit preservation, tracked `target/` precedence, inline `mod` scope + `use super::*` + `cfg(test)` targets, sidecar watchdog | 44/44 (12 planted bugs) |
| `fidelity_and_fast_slice.qnt` | Minimal-slice `validate_scoped` equivalence, lossless order-preserving projection (`sys.path` / `mod` order / JSDoc), `tests/` crate-name & out-of-line `#[cfg(test)]` edges, deleted-file routing + hashed manifest cache, sound baseline-delta `TS2307`, empty-tx guard | 55/55 (14 planted bugs) |
| `network_tx_server.qnt` | Networked tx server: lease-backed txs + reaper pin reclamation, exactly-once idempotent retries, lock-free Phase 1 + Phase 2 CAS (`tx.deps U impacted U deps(impacted)`), failed-commit tx survival, staged-read overlay isolation | 43/43 (12 planted bugs) |
| `delta_and_readpool.qnt` | O(k) VM delta bundles (snapshot/tx equivalence, atomic symlink/path/hard-link safe apply, tx-owner ACL) + SQLite WAL ReadPool (single-snapshot pinned reads, strict lock-order deadlock freedom) | 41/41 (9 planted bugs) |
| `dynamic_repo_onboard.qnt` | Dynamic `POST /v1/repos` onboarding: atomic `registry.json` (tmp + fsync + rename) + live-reload coherence, concurrent `Importing -> Ready \| Failed` never rebuilding/evicting open handles under active txs/leases, fail-closed rollback (nothing half-imported routed or persisted), 409 duplicate `repo_id` (incl. in-flight), `Admin`-only RBAC | 26/26 (8 planted bugs) |
| `text_and_warm_runner.qnt` | Passthrough text containers (`text=builtin` fallback routing: a configured language adapter always wins, unconfigured files fail closed without it, atomic mixed code + text commits incl. Phase 2 manifest races, byte-lossless CRLF / BOM round-trip) + warm per-slot `CARGO_TARGET_DIR` isolation (exclusive slots and target dirs, no cross-contamination, `repo_root` never written) | 32/32 (8 planted bugs) |
| `adapter_promotion.qnt` | Atomic live adapter promotion (`POST /v1/repos/{repo}/adapters`, `repo add-adapter`): byte-exact projection gate, fail-closed `422` (registry, live routers and `main` untouched), write-ahead journal crash recovery (roll forward / discard) keeping `registry.json` and `main`'s languages coherent, MVCC safety of concurrent txs (unrelated stay valid, stale writes to promoted containers conflict), Admin + `*`-for-stdio RBAC | 28/28 (8 planted bugs) |
| `offlock_tx_staging.qnt` | Off-lock tx staging & `preview_tx` (issue #64, `./check.sh offlock_tx_staging`): every tx-scoped op split into brief-lock halves (`start_stage`/`finish_stage`, `start_preview`/`finish_preview`, `start_commit`/`finish_commit`) with no lock held between them; per-tx `Mutating`/`Committing` guard (`TxBusy`), no lost acknowledged staged write, never `Mutating` and `Committing` at once, abort/reap mid-stage never resurrected by a late `finish_stage`, cross-tx progress (another tx off-lock never blocks `begin_tx`/`start_stage`/`finish_stage`/abort/commit), pure preview; 3 txs exhaustive + 4-tx stress sim | 18/18 (4 planted bugs) |
| `parked/green.qnt` | Parked reference model for optional CI `green` ref auto-revert policy | Parked |

## Modeling Discipline

1. **Keep state minimal:** Canonicalize idle records and avoid ghost history sets so exhaustive TLC runs finish in 3 to 32 seconds instead of 30 minutes.
2. **Pair every guard with a planted bug:** Every check verifies that disabling a protocol guard violates a target safety invariant.
3. **Verify reachability:** Each model checks that key protocol transitions (commits, 4-way merges, `rebase_tx`, GC reclamation, clean sync) are reachable and not vacuously satisfied.
