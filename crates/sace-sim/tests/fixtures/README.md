# Test fixtures

## `legacy_v0_store.db`

A `SqliteStore` database written by the **pre-zstd** build (commit `6094793`): rowid index
tables, full JSON `snapshots.sym_hashes` / `ctr_hashes` manifests, and raw JSON blob payloads.
It holds the `build_legacy_recipe` history from `../it/ws2_corpus.rs` (root + pin, deltas
1..=6, `gc_sweep`, deltas 7..=9), and is read by
`legacy_db_written_by_previous_build_opens_gcs_and_accepts_commits`.

To regenerate it, build a tiny binary against `git archive 6094793 crates/sace-core` (with the
workspace-inherited fields in its `Cargo.toml` filled in, and the `.unwrap()` after
`pin_snapshot` dropped: that build returned `()`) that includes `ws2_corpus.rs` via
`#[path]`, then:

```rust
let mut store = SqliteStore::open("legacy-raw.db", 4).unwrap();
ws2_corpus::build_legacy_recipe(&mut store);
```

and `VACUUM INTO 'legacy_v0_store.db'`.
