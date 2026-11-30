//! Workstream 2 (SACE v3): zstd blob compression + manifest pruning in `SqliteStore`, and the
//! warm persistent `tsgo` validation backend in the TypeScript adapter.
//!
//! Storage tests build a deterministic synthetic 5,000-symbol TypeScript-like repo (adapter-shaped
//! `sym_`/`ctr_` ids, see `tests/it/ws2_corpus.rs`), commit 40 O(k) deltas on top of it, and check:
//!   * blob payloads compress and the whole file shrinks vs. the same DB with raw JSON blobs,
//!   * every symbol/container round-trips identically across restarts and after `gc_sweep()`,
//!   * a database written by the PRE-zstd build (`tests/fixtures/legacy_v0_store.db`) opens,
//!     reads, GCs and accepts new commits, and per-row mixed raw/zstd blobs decode side by side.
//!
//! tsgo tests compare the warm `tsgo` API session against the cold `tsgo --noEmit` CLI and `tsc`
//! on `(symbol_id, line)`, check warm-session staleness and fail-closed config errors, and check
//! the CLI fallback when the warm server dies.

use crate::ws2_corpus;
use rusqlite::{Connection, params};
use sace_adapter_stdio::StdioAdapter;
use sace_engine::{LanguageAdapter, ObjectStore, SoundnessMode};
use sace_model::{Commit, Container, EdgeKind, Snapshot, SymbolId, SymbolVersion};
use sace_store_sqlite::SqliteStore;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use ws2_corpus::{
    Dims, LEGACY_DIMS, LEGACY_PIN, commit_steps, container_id, display_name, expected_head,
    root_snapshot, symbol_id,
};

// ───────────────────────────── Helpers ─────────────────────────────

/// Display-only compression ratio `a / b` (byte counts here are far below 2^52).
fn ratio(a: impl TryInto<i64>, b: impl TryInto<i64>) -> f64 {
    let (Ok(a), Ok(b)) = (a.try_into(), b.try_into()) else {
        return f64::NAN;
    };
    #[expect(
        clippy::cast_precision_loss,
        reason = "display-only ratio of sub-2^52 byte counts"
    )]
    let r = a as f64 / b as f64;
    r
}

const BENCH: Dims = Dims {
    containers: 250,
    per_container: 20,
    syms_per_delta: 5,
};

const BENCH_DELTA_COMMITS: usize = 40;

struct BenchDb {
    root: Snapshot,
    head: Snapshot,
    /// `version_hash` / `container_hash` -> raw `serde_json` payload of every unique blob ever written.
    raw_sym_blobs: BTreeMap<String, Vec<u8>>,
    raw_ctr_blobs: BTreeMap<String, Vec<u8>>,
}

/// Build the synthetic repo (root pinned) + 40 O(k) delta commits at `path`, then close the store.
fn build_bench_db(path: &Path) -> BenchDb {
    let root = root_snapshot(BENCH);
    assert_eq!(root.symbols.len(), BENCH.containers * BENCH.per_container);
    let mut raw_sym_blobs = BTreeMap::new();
    let mut raw_ctr_blobs = BTreeMap::new();
    let mut record = |snap_syms: &BTreeMap<SymbolId, SymbolVersion>,
                      snap_ctrs: &BTreeMap<String, Container>| {
        for sv in snap_syms.values() {
            raw_sym_blobs.insert(sv.version_hash.clone(), serde_json::to_vec(sv).unwrap());
        }
        for c in snap_ctrs.values() {
            raw_ctr_blobs.insert(c.container_hash.clone(), serde_json::to_vec(c).unwrap());
        }
    };
    record(&root.symbols, &root.containers);
    for step in 1..=BENCH_DELTA_COMMITS {
        let (s, c) = ws2_corpus::delta_for_step(BENCH, step);
        record(&s, &c);
    }

    let mut store = SqliteStore::open(path, 4).unwrap();
    store.ensure_root(root.clone(), "main").unwrap();
    store
        .pin_snapshot("bench-history", root.snapshot_id.clone())
        .unwrap();
    let mut head = root.clone();
    commit_steps(&mut store, BENCH, &mut head, 1..=BENCH_DELTA_COMMITS);
    drop(store);
    assert_eq!(head, expected_head(BENCH, BENCH_DELTA_COMMITS));

    BenchDb {
        root,
        head,
        raw_sym_blobs,
        raw_ctr_blobs,
    }
}

fn file_len(p: &Path) -> u64 {
    fs::metadata(p).map_or(0, |m| m.len())
}

/// DB + WAL bytes on disk (WAL is normally folded in and removed when the last connection closes).
fn on_disk_bytes(db: &Path) -> u64 {
    let wal = PathBuf::from(format!("{}-wal", db.display()));
    file_len(db) + file_len(&wal)
}

fn vacuumed_bytes(db: &Path) -> u64 {
    let out = PathBuf::from(format!("{}.vacuum", db.display()));
    let _ = fs::remove_file(&out);
    let conn = Connection::open(db).unwrap();
    conn.execute("VACUUM INTO ?1", params![out.to_str().unwrap()])
        .unwrap();
    drop(conn);
    let n = file_len(&out);
    let _ = fs::remove_file(&out);
    n
}

fn sum_i64(conn: &Connection, sql: &str) -> i64 {
    conn.query_row(sql, [], |r| r.get::<_, Option<i64>>(0))
        .unwrap()
        .unwrap_or(0)
}

fn fresh_db_path(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("sace_ws2_{tag}_{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir.join("store.db")
}

fn count_raw_json_blobs(db: &Path) -> i64 {
    let conn = Connection::open(db).unwrap();
    sum_i64(
        &conn,
        "SELECT COUNT(*) FROM symbol_blobs WHERE hex(substr(payload, 1, 1)) = '7B'",
    )
}

fn assert_snapshot_contents_eq(got: &Snapshot, want: &Snapshot, ctx: &str) {
    assert_eq!(got.symbols.len(), want.symbols.len(), "{ctx}: symbol count");
    assert_eq!(
        got.containers.len(),
        want.containers.len(),
        "{ctx}: container count"
    );
    for (id, sv) in &want.symbols {
        assert_eq!(got.symbols.get(id), Some(sv), "{ctx}: symbol {id} differs");
    }
    for (id, ctr) in &want.containers {
        assert_eq!(
            got.containers.get(id),
            Some(ctr),
            "{ctx}: container {id} differs"
        );
    }
}

/// Every point/index query that decodes blob payloads must agree with the in-memory snapshot.
fn assert_queries_match(store: &SqliteStore, snap: &Snapshot, d: Dims, ctx: &str) {
    let sid = &snap.snapshot_id;
    let pc = 10.min(d.containers - 1);

    for i in 0..d.per_container {
        let probe = symbol_id(pc, i);
        assert_eq!(
            store.get_symbol_in_snapshot(sid, &probe).unwrap().as_ref(),
            snap.symbols.get(&probe),
            "{ctx}: get_symbol_in_snapshot"
        );
    }

    let ctr_id = container_id(pc);
    let mut want_members: Vec<SymbolVersion> = snap
        .symbols
        .values()
        .filter(|sv| sv.alive && sv.container_id == ctr_id)
        .cloned()
        .collect();
    want_members.sort_by(|a, b| a.symbol_id.cmp(&b.symbol_id));
    let mut got_members = store.container_members_in_snapshot(sid, &ctr_id).unwrap();
    got_members.sort_by(|a, b| a.symbol_id.cmp(&b.symbol_id));
    assert_eq!(
        got_members, want_members,
        "{ctx}: container_members_in_snapshot"
    );

    let want_ctrs: BTreeSet<_> = [ctr_id.clone()].into_iter().collect();
    let got_ctrs = store.get_containers_in_snapshot(sid, &want_ctrs).unwrap();
    assert_eq!(
        got_ctrs.get(&ctr_id),
        snap.containers.get(&ctr_id),
        "{ctx}: get_containers_in_snapshot"
    );

    let prefix = format!("src/mod{pc}");
    let listed = store.list_containers_in_snapshot(sid, &prefix).unwrap();
    let mut want_listed: Vec<&Container> = snap
        .containers
        .values()
        .filter(|c| c.path_meta.starts_with(&prefix))
        .collect();
    want_listed.sort_by(|a, b| a.container_id.cmp(&b.container_id));
    assert_eq!(
        listed.iter().collect::<Vec<_>>(),
        want_listed,
        "{ctx}: list_containers_in_snapshot"
    );
    assert_eq!(
        store.list_containers_in_snapshot(sid, "").unwrap().len(),
        snap.containers.len()
    );

    let callers_of = |target: &str| -> BTreeSet<SymbolId> {
        snap.symbols
            .values()
            .filter(|sv| {
                sv.alive
                    && sv
                        .refs
                        .iter()
                        .any(|e| e.to == target && e.kind != EdgeKind::Unresolved)
            })
            .map(|sv| sv.symbol_id.clone())
            .collect()
    };
    let target = (0..d.per_container)
        .map(|i| symbol_id(pc, i))
        .find(|t| !callers_of(t).is_empty())
        .expect("some probe symbol has callers");
    assert_eq!(
        store.reverse_callers_in_snapshot(sid, &target).unwrap(),
        callers_of(&target),
        "{ctx}: reverse_callers_in_snapshot"
    );

    let q = display_name(pc, 1);
    let hits = store.search_symbols_in_snapshot(sid, &q, 100).unwrap();
    let want_hits: BTreeSet<&str> = snap
        .symbols
        .values()
        .filter(|sv| sv.alive && sv.display_name.contains(&q))
        .map(|sv| sv.symbol_id.as_str())
        .collect();
    let got_hits: BTreeSet<&str> = hits.iter().map(|sv| sv.symbol_id.as_str()).collect();
    assert_eq!(got_hits, want_hits, "{ctx}: search_symbols_in_snapshot");
    for sv in &hits {
        assert_eq!(
            Some(sv),
            snap.symbols.get(&sv.symbol_id),
            "{ctx}: search payload"
        );
    }

    let needle = format!("orders_{pc} WHERE id");
    let grep = store.grep_in_snapshot(sid, &needle, 1000).unwrap();
    let want_grep: BTreeSet<&str> = snap
        .symbols
        .values()
        .filter(|sv| sv.alive && sv.body.contains(&needle))
        .map(|sv| sv.symbol_id.as_str())
        .collect();
    assert!(!want_grep.is_empty());
    let got_grep: BTreeSet<&str> = grep.iter().map(|sv| sv.symbol_id.as_str()).collect();
    assert_eq!(got_grep, want_grep, "{ctx}: grep_in_snapshot");

    let closure = store.get_closure_snapshot(sid, &want_ctrs).unwrap();
    assert!(!closure.containers.is_empty(), "{ctx}: closure containers");
    for (id, sv) in &closure.symbols {
        assert_eq!(Some(sv), snap.symbols.get(id), "{ctx}: closure symbol {id}");
    }
    for (id, ctr) in &closure.containers {
        assert_eq!(
            Some(ctr),
            snap.containers.get(id),
            "{ctx}: closure container {id}"
        );
    }
}

fn live_blob_counts(snaps: &[&Snapshot]) -> (usize, usize) {
    let syms: BTreeSet<&String> = snaps
        .iter()
        .flat_map(|s| s.symbols.values().map(|sv| &sv.version_hash))
        .collect();
    let ctrs: BTreeSet<&String> = snaps
        .iter()
        .flat_map(|s| s.containers.values().map(|c| &c.container_hash))
        .collect();
    (syms.len(), ctrs.len())
}

// ───────────────────────────── Storage tests ─────────────────────────────

/// Compression ratio report + assertion on the synthetic 5,000-symbol repo. Thresholds are set
/// from measured values (blob ratio ~2.0x, whole-file ~1.5x vs. raw-JSON blobs), not targets.
#[test]
fn zstd_storage_compression_ratio_on_5000_symbol_repo() {
    let db = fresh_db_path("ratio");
    let bench = build_bench_db(&db);

    let disk = on_disk_bytes(&db);
    let vacuumed = vacuumed_bytes(&db);
    let raw_sym: usize = bench.raw_sym_blobs.values().map(Vec::len).sum();
    let raw_ctr: usize = bench.raw_ctr_blobs.values().map(Vec::len).sum();
    let raw_blob_bytes = i64::try_from(raw_sym + raw_ctr).unwrap();

    let conn = Connection::open(&db).unwrap();
    let stored_sym = sum_i64(&conn, "SELECT SUM(length(payload)) FROM symbol_blobs");
    let stored_ctr = sum_i64(&conn, "SELECT SUM(length(payload)) FROM container_blobs");
    let manifest = sum_i64(
        &conn,
        "SELECT SUM(length(sym_hashes) + length(ctr_hashes)) FROM snapshots",
    );
    let blob_rows = sum_i64(&conn, "SELECT COUNT(*) FROM symbol_blobs");
    let zstd_rows = sum_i64(
        &conn,
        "SELECT COUNT(*) FROM symbol_blobs WHERE substr(payload, 1, 4) = CAST('ZSTD' AS BLOB)",
    );
    drop(conn);

    // Same database with every blob rewritten as raw JSON (what older builds stored), for an
    // apples-to-apples whole-file comparison of the blob codec.
    let raw_copy = PathBuf::from(format!("{}.rawjson", db.display()));
    {
        let conn = Connection::open(&db).unwrap();
        conn.execute("VACUUM INTO ?1", params![raw_copy.to_str().unwrap()])
            .unwrap();
        drop(conn);
        let mut conn = Connection::open(&raw_copy).unwrap();
        let tx = conn.transaction().unwrap();
        for (h, raw) in &bench.raw_sym_blobs {
            tx.execute(
                "UPDATE symbol_blobs SET payload = ?1 WHERE version_hash = ?2",
                params![raw, h],
            )
            .unwrap();
        }
        for (h, raw) in &bench.raw_ctr_blobs {
            tx.execute(
                "UPDATE container_blobs SET payload = ?1 WHERE container_hash = ?2",
                params![raw, h],
            )
            .unwrap();
        }
        tx.commit().unwrap();
    }
    let raw_copy_vacuumed = vacuumed_bytes(&raw_copy);

    let stored_blob_bytes = stored_sym + stored_ctr;
    let blob_ratio = ratio(raw_blob_bytes, stored_blob_bytes);
    let file_ratio = ratio(raw_copy_vacuumed, vacuumed);
    eprintln!(
        "[STORAGE] symbols={} unique_sym_blobs={blob_rows} raw_blob_json={raw_blob_bytes} B stored_blobs={stored_blob_bytes} B \
         (blob ratio {blob_ratio:.2}x) manifests={manifest} B db_on_disk={disk} B vacuumed={vacuumed} B \
         same_db_raw_json_blobs_vacuumed={raw_copy_vacuumed} B (file ratio {file_ratio:.2}x)",
        bench.head.symbols.len()
    );

    assert_eq!(
        usize::try_from(blob_rows).unwrap(),
        bench.raw_sym_blobs.len()
    );
    assert_eq!(
        zstd_rows, blob_rows,
        "every new blob carries the ZSTD magic header"
    );
    // Per-blob zstd level 3 on ~1.7 KB JSON blobs (each with 4-5 incompressible 64-hex hashes).
    assert!(
        blob_ratio >= 1.75,
        "zstd blob ratio too low: {blob_ratio:.2}x"
    );
    // Redundant JSON manifests are no longer stored (one "{}" pair per snapshot).
    assert!(
        manifest <= 4 * (i64::try_from(BENCH_DELTA_COMMITS).unwrap() + 1),
        "manifests still stored: {manifest} B"
    );
    // Whole file (blobs + every index + FTS5) vs the same DB with raw JSON blobs.
    assert!(
        file_ratio >= 1.3,
        "compressed DB not meaningfully smaller: {file_ratio:.2}x"
    );

    let _ = fs::remove_dir_all(db.parent().unwrap());
}

/// Every symbol & container round-trips identically across restarts and after `gc_sweep()`.
#[test]
fn zstd_store_roundtrips_across_restart_and_gc() {
    let db = fresh_db_path("roundtrip");
    let bench = build_bench_db(&db);

    // Restart #1 with a zero-capacity cache so every read hits SQLite.
    {
        let store = SqliteStore::open(&db, 0).unwrap();
        let (_, head) = store.head_snapshot("main").unwrap();
        assert_eq!(head.snapshot_id, bench.head.snapshot_id);
        assert_snapshot_contents_eq(&head, &bench.head, "head after restart");
        let root = store.get_snapshot(&bench.root.snapshot_id).unwrap();
        assert_snapshot_contents_eq(&root, &bench.root, "pinned root after restart");
        let mid = expected_head(BENCH, 17);
        assert_snapshot_contents_eq(
            &store.get_snapshot(&mid.snapshot_id).unwrap(),
            &mid,
            "historical delta",
        );
        assert_queries_match(&store, &bench.head, BENCH, "head after restart");
        assert_queries_match(&store, &bench.root, BENCH, "historical root after restart");
        assert_eq!(store.stats().ram_cache_entries, 0);
    }

    // GC: intermediate deltas are reclaimed, HEAD is compacted in place, pinned root survives.
    {
        let mut store = SqliteStore::open(&db, 2).unwrap();
        assert_eq!(store.stats().disk_snapshots, BENCH_DELTA_COMMITS + 1);
        assert_eq!(store.gc_sweep(), BENCH_DELTA_COMMITS - 1);
        let after = store.stats();
        assert_eq!(after.disk_snapshots, 2);
        assert!(after.ram_cache_entries <= after.ram_cache_capacity);
        let (syms, ctrs) = live_blob_counts(&[&bench.root, &bench.head]);
        assert_eq!(after.disk_symbol_blobs, syms, "exact blob GC");
        assert_eq!(after.disk_container_blobs, ctrs, "exact container GC");
    }

    // Restart #2 after GC.
    {
        let mut store = SqliteStore::open(&db, 0).unwrap();
        let (_, head) = store.head_snapshot("main").unwrap();
        assert_snapshot_contents_eq(&head, &bench.head, "head after gc+restart");
        let root = store.get_snapshot(&bench.root.snapshot_id).unwrap();
        assert_snapshot_contents_eq(&root, &bench.root, "pinned root after gc+restart");
        assert_queries_match(&store, &bench.head, BENCH, "head after gc+restart");
        assert_queries_match(&store, &bench.root, BENCH, "root after gc+restart");

        // Unpin the root: a second GC reclaims it and exactly HEAD's blobs remain.
        store.unpin("bench-history");
        assert_eq!(store.gc_sweep(), 1);
        let st = store.stats();
        assert_eq!(st.disk_snapshots, 1);
        assert_eq!(st.disk_symbol_blobs, live_blob_counts(&[&bench.head]).0);
        let (_, head) = store.head_snapshot("main").unwrap();
        assert_snapshot_contents_eq(&head, &bench.head, "head after final gc");
    }

    let _ = fs::remove_dir_all(db.parent().unwrap());
}

/// A database written by the PRE-zstd build (`6094793`): rowid tables, full JSON `sym_hashes` /
/// `ctr_hashes` manifests, raw JSON blobs, a GC-compacted base and a delta chain on top of it.
/// Regenerate with `tests/fixtures/README.md`.
#[test]
fn legacy_db_written_by_previous_build_opens_gcs_and_accepts_commits() {
    let d = LEGACY_DIMS;
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/legacy_v0_store.db");
    let db = fresh_db_path("legacy_v0");
    fs::copy(&fixture, &db).unwrap();

    // Sanity: the fixture really is in the old format.
    {
        let conn = Connection::open(&db).unwrap();
        assert_eq!(
            count_raw_json_blobs(&db),
            sum_i64(&conn, "SELECT COUNT(*) FROM symbol_blobs")
        );
        assert!(
            sum_i64(
                &conn,
                "SELECT COUNT(*) FROM snapshots WHERE length(sym_hashes) > 2"
            ) >= 4
        );
        let edges_sql: String = conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE name = 'head_edges'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(
            !edges_sql.contains("WITHOUT ROWID"),
            "fixture must use the old rowid schema"
        );
    }

    let root = root_snapshot(d);
    let head9 = expected_head(d, 9);
    let head7 = expected_head(d, 7);
    {
        let store = SqliteStore::open(&db, 0).unwrap();
        let (_, head) = store.head_snapshot("main").unwrap();
        assert_eq!(head.snapshot_id, head9.snapshot_id);
        assert_snapshot_contents_eq(&head, &head9, "legacy head (delta chain on compacted base)");
        assert_snapshot_contents_eq(
            &store.get_snapshot(&root.snapshot_id).unwrap(),
            &root,
            "legacy pinned root",
        );
        assert_snapshot_contents_eq(
            &store.get_snapshot(&head7.snapshot_id).unwrap(),
            &head7,
            "legacy historical delta",
        );
        assert_queries_match(&store, &head9, d, "legacy head");
        assert_queries_match(&store, &root, d, "legacy root");
    }

    // GC on the legacy DB: compacts HEAD (d9) in place; reclaims compacted d6 base + d7 + d8.
    {
        let mut store = SqliteStore::open(&db, 0).unwrap();
        assert_eq!(store.gc_sweep(), 3);
        let st = store.stats();
        assert_eq!(st.disk_snapshots, 2);
        let (syms, ctrs) = live_blob_counts(&[&root, &head9]);
        assert_eq!(st.disk_symbol_blobs, syms, "exact blob GC on legacy DB");
        assert_eq!(
            st.disk_container_blobs, ctrs,
            "exact container GC on legacy DB"
        );
    }
    {
        let mut store = SqliteStore::open(&db, 0).unwrap();
        let (_, head) = store.head_snapshot("main").unwrap();
        assert_snapshot_contents_eq(&head, &head9, "legacy head after gc+restart");
        assert_snapshot_contents_eq(
            &store.get_snapshot(&root.snapshot_id).unwrap(),
            &root,
            "legacy root after gc",
        );
        assert_queries_match(&store, &head9, d, "legacy head after gc");

        // New commit with the new build on top of the legacy DB, then GC again.
        let mut head = head9.clone();
        commit_steps(&mut store, d, &mut head, 10..=10);
        assert_eq!(store.gc_sweep(), 1);
        let (_, got) = store.head_snapshot("main").unwrap();
        assert_snapshot_contents_eq(
            &got,
            &expected_head(d, 10),
            "head after new commit on legacy DB",
        );
        store.unpin(LEGACY_PIN);
        assert_eq!(store.gc_sweep(), 1);
        assert_eq!(
            store.stats().disk_symbol_blobs,
            live_blob_counts(&[&head]).0
        );
    }
    {
        let store = SqliteStore::open(&db, 0).unwrap();
        let head10 = expected_head(d, 10);
        let (_, got) = store.head_snapshot("main").unwrap();
        assert_snapshot_contents_eq(&got, &head10, "legacy DB head after restart");
        assert_queries_match(&store, &head10, d, "legacy DB head after restart");
        let (step10_syms, _) = ws2_corpus::delta_for_step(d, 10);
        let conn = Connection::open(&db).unwrap();
        // The legacy DB had no body index: the first new-build commit backfilled it to HEAD, so
        // `grep_in_snapshot` above ran on the FTS5 path (and matched the full-scan oracle).
        let fts_synced: String = conn
            .query_row(
                "SELECT snapshot_id FROM head_bodies_fts_synced WHERE ref_name = 'main'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            fts_synced, head10.snapshot_id,
            "body index backfilled on legacy DB"
        );
        for sv in step10_syms.values() {
            let payload: Vec<u8> = conn
                .query_row(
                    "SELECT payload FROM symbol_blobs WHERE version_hash = ?1",
                    params![sv.version_hash],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(
                &payload[..4],
                b"ZSTD",
                "blobs written by the new build are compressed"
            );
        }
        assert!(
            count_raw_json_blobs(&db) > 0,
            "untouched legacy rows are read in place"
        );
    }

    let _ = fs::remove_dir_all(db.parent().unwrap());
}

/// Per-row mixing: raw JSON blob rows (`b"{"...`) and a legacy manifest-only snapshot row decode
/// transparently next to new zstd rows, and survive GC.
#[test]
fn legacy_uncompressed_blobs_decode_alongside_zstd_blobs() {
    let d = Dims {
        containers: 12,
        per_container: 8,
        syms_per_delta: 2,
    };
    let db = fresh_db_path("legacy_mixed");
    let root = root_snapshot(d);
    {
        let mut store = SqliteStore::open(&db, 0).unwrap();
        store.ensure_root(root.clone(), "main").unwrap();
    }
    assert_eq!(
        count_raw_json_blobs(&db),
        0,
        "new writes must be zstd-compressed"
    );

    // Rewrite half of the blobs (and one container) as legacy raw JSON, exactly as old builds stored them.
    let legacy_syms: Vec<&SymbolVersion> = root.symbols.values().step_by(2).collect();
    let legacy_ctr = root.containers.values().next().unwrap();
    let mut legacy_snap = root.clone();
    legacy_snap
        .symbols
        .retain(|_, sv| legacy_syms.iter().any(|l| l.symbol_id == sv.symbol_id));
    legacy_snap.compute_id();
    {
        let conn = Connection::open(&db).unwrap();
        for sv in &legacy_syms {
            let n = conn
                .execute(
                    "UPDATE symbol_blobs SET payload = ?1 WHERE version_hash = ?2",
                    params![serde_json::to_vec(sv).unwrap(), sv.version_hash],
                )
                .unwrap();
            assert_eq!(n, 1);
        }
        conn.execute(
            "UPDATE container_blobs SET payload = ?1 WHERE container_hash = ?2",
            params![
                serde_json::to_vec(legacy_ctr).unwrap(),
                legacy_ctr.container_hash
            ],
        )
        .unwrap();

        // A legacy manifest-only snapshot row (full JSON `sym_hashes`, no indexed rows).
        let sym_json: BTreeMap<&String, &String> = legacy_snap
            .symbols
            .iter()
            .map(|(k, v)| (k, &v.version_hash))
            .collect();
        let ctr_json: BTreeMap<&String, &String> = legacy_snap
            .containers
            .iter()
            .map(|(k, v)| (k, &v.container_hash))
            .collect();
        conn.execute(
            "INSERT INTO snapshots(snapshot_id, parent_snapshot_id, sym_hashes, ctr_hashes) VALUES (?1, NULL, ?2, ?3)",
            params![
                legacy_snap.snapshot_id,
                serde_json::to_string(&sym_json).unwrap(),
                serde_json::to_string(&ctr_json).unwrap()
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO gc_pins(pin_id, snapshot_id) VALUES ('legacy', ?1)",
            params![legacy_snap.snapshot_id],
        )
        .unwrap();
    }
    assert_eq!(
        usize::try_from(count_raw_json_blobs(&db)).unwrap(),
        legacy_syms.len()
    );

    let mut store = SqliteStore::open(&db, 0).unwrap();
    let (_, head) = store.head_snapshot("main").unwrap();
    assert_snapshot_contents_eq(&head, &root, "mixed legacy/zstd head");
    assert_queries_match(&store, &root, d, "mixed legacy/zstd head");
    assert_snapshot_contents_eq(
        &store.get_snapshot(&legacy_snap.snapshot_id).unwrap(),
        &legacy_snap,
        "manifest-only snapshot",
    );

    // New delta write on top of a mixed DB is compressed; legacy rows stay readable through GC.
    let mut edited = root.symbols.values().nth(1).unwrap().clone();
    edited.body.push_str("\n// edited");
    edited.rehash();
    let mut next = root.clone();
    next.symbols
        .insert(edited.symbol_id.clone(), edited.clone());
    next.compute_id();
    let parent_cid = store.get_ref("main").unwrap();
    let delta: BTreeMap<_, _> = [(edited.symbol_id.clone(), edited.clone())]
        .into_iter()
        .collect();
    let commit = Commit::new(
        vec![parent_cid.clone()],
        next.snapshot_id.clone(),
        "a",
        1,
        delta.keys().cloned().collect(),
    );
    store
        .commit_delta(
            "main",
            &parent_cid,
            &root.snapshot_id,
            next.snapshot_id.clone(),
            commit,
            &delta,
            &BTreeMap::new(),
        )
        .unwrap();
    store.gc_sweep();
    drop(store);

    let store = SqliteStore::open(&db, 0).unwrap();
    let (_, head) = store.head_snapshot("main").unwrap();
    assert_snapshot_contents_eq(&head, &next, "head after delta + gc on mixed DB");
    assert_snapshot_contents_eq(
        &store.get_snapshot(&legacy_snap.snapshot_id).unwrap(),
        &legacy_snap,
        "manifest-only snapshot after gc",
    );
    drop(store);

    let conn = Connection::open(&db).unwrap();
    let edited_payload: Vec<u8> = conn
        .query_row(
            "SELECT payload FROM symbol_blobs WHERE version_hash = ?1",
            params![edited.version_hash],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        &edited_payload[..4],
        b"ZSTD",
        "new blob must carry the zstd magic header"
    );
    drop(conn);
    assert_eq!(
        usize::try_from(count_raw_json_blobs(&db)).unwrap(),
        legacy_syms.len(),
        "legacy rows are read in place, not rewritten"
    );

    let _ = fs::remove_dir_all(db.parent().unwrap());
}

// ───────────────────────────── tsgo backend tests ─────────────────────────────

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf()
}

/// Spawn the TS adapter with `SACE_TS_ENGINE=<engine>` plus extra env (e.g. `SACE_TSGO_MODE`).
fn spawn_ts(engine: &str, extra_env: &[(&str, &str)]) -> StdioAdapter {
    let script = workspace_root().join("adapters/ts/dist/index.js");
    assert!(
        script.exists(),
        "build adapters/ts first: missing {}",
        script.display()
    );
    let mut envs: Vec<(&str, &str)> = vec![("SACE_TS_ENGINE", engine)];
    envs.extend_from_slice(extra_env);
    StdioAdapter::spawn_with_env(
        "typescript",
        SoundnessMode::StaticSound,
        "node",
        &[script.to_str().unwrap()],
        &envs,
    )
    .expect("spawn TS adapter sidecar")
}

/// Fixture with non-ASCII text (multi-byte UTF-8, astral-plane emoji) before the error sites.
fn write_unicode_fixture(dir: &Path) {
    fs::create_dir_all(dir.join("src")).unwrap();
    fs::write(
        dir.join("src/money.ts"),
        r#"export interface Money {
  cents: number;
  currency: "USD" | "EUR";
}

export const Money = {
  usd(cents: number): Money {
    return { cents, currency: "USD" };
  },
};
"#,
    )
    .unwrap();
    fs::write(
        dir.join("src/labels.ts"),
        r#"export const EURO_SIGN: string = "€ — 价格 — 💶";

export function formatPrice(cents: number): string {
  const label = "Prix total — € 💶 ünïcödé";
  return `${label} ${(cents / 100).toFixed(2)}`;
}

export function priceTag(cents: number): string {
  return formatPrice(cents);
}
"#,
    )
    .unwrap();
    fs::write(
        dir.join("src/checkout.ts"),
        r#"import { Money } from "./money.js";
import { formatPrice } from "./labels.js";

export function checkoutTotal(subtotalCents: number): Money {
  return Money.usd(subtotalCents);
}

export function receiptLine(total: Money): string {
  return formatPrice(total.cents);
}
"#,
    )
    .unwrap();
}

fn find_sym<'a>(snap: &'a Snapshot, name: &str, ns: &str) -> &'a SymbolVersion {
    snap.symbols
        .values()
        .find(|sv| sv.alive && sv.display_name == name && sv.namespace == ns)
        .unwrap_or_else(|| panic!("symbol {name}/{ns} not found"))
}

fn with_body(snap: &Snapshot, id: &str, body: &str) -> Snapshot {
    let mut s = snap.clone();
    let sv = s.symbols.get_mut(id).unwrap();
    sv.body = body.to_string();
    sv.rehash();
    s.compute_id();
    s
}

fn ids(list: &[&str]) -> BTreeSet<SymbolId> {
    list.iter().map(ToString::to_string).collect()
}

/// `(symbol_id, line)` — what every engine (tsgo API, tsgo CLI, tsc) must agree on.
fn sym_lines(res: Result<(), Vec<sace_model::Diagnostic>>) -> BTreeSet<(String, usize)> {
    diag_keys(res).into_iter().map(|(s, l, _)| (s, l)).collect()
}

/// `(symbol_id, line, "TSxxxx")` for the two `tsgo` backends (tsc messages carry no code prefix).
fn diag_keys(res: Result<(), Vec<sace_model::Diagnostic>>) -> BTreeSet<(String, usize, String)> {
    match res {
        Ok(()) => BTreeSet::new(),
        Err(diags) => diags
            .into_iter()
            .map(|d| {
                let code = d.message.split(':').next().unwrap_or("").to_string();
                (d.symbol_id, d.line as usize, code)
            })
            .collect(),
    }
}

const BROKEN_FORMAT_PRICE: &str = r#"export function formatPrice(cents: number): string {
  const label = "Prix total — € 💶 ünïcödé";
  const n: number = label;
  return `${label} ${(cents / 100).toFixed(2) + n}`;
}"#;

/// Error token at COLUMN 1 right after astral-plane emoji: any UTF-8 / code-point / UTF-16 offset
/// mix-up shifts the position onto the previous line.
const COL1_FORMAT_PRICE: &str = r#"export function formatPrice(cents: number): string {
  const label = "💶💶💶 Prix — € 价格 ünï 💶";
undefinedPriceHelper(label);
  return `${label} ${(cents / 100).toFixed(2)}`;
}"#;

/// Syntax error (unterminated call) inside the symbol.
const SYNTAX_FORMAT_PRICE: &str = r#"export function formatPrice(cents: number): string {
  const label = "Prix — € 💶";
  return label.concat((cents / 100).toFixed(2);
}"#;

/// `formatPrice` now takes a string: unchanged `receiptLine` breaks through its changed dependency.
const STRING_FORMAT_PRICE: &str = r#"export function formatPrice(cents: string): string {
  const label = "Prix total — € 💶 ünïcödé";
  return `${label} ${cents}`;
}"#;

/// Differential check: warm `tsgo` API session vs cold `tsgo --noEmit` CLI vs `tsc` must agree on
/// `(symbol_id, line, code)` for errors behind multi-byte text, and for an unchanged caller broken
/// by a changed dependency.
#[test]
fn warm_tsgo_api_matches_cli_and_tsc_on_symbol_and_line() {
    let tmp = std::env::temp_dir().join(format!("sace_ws2_tsdiff_{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    write_unicode_fixture(&tmp);

    let api = spawn_ts("tsgo", &[("SACE_TSGO_MODE", "api-only")]);
    let cli = spawn_ts("tsgo", &[("SACE_TSGO_MODE", "cli")]);
    let tsc = spawn_ts("tsc", &[]);
    let snap = api.import_repo(tmp.to_str().unwrap()).unwrap();
    let _ = cli.import_repo(tmp.to_str().unwrap()).unwrap();
    let _ = tsc.import_repo(tmp.to_str().unwrap()).unwrap();

    let all: BTreeSet<SymbolId> = snap.symbols.keys().cloned().collect();
    for (name, a) in [("api", &api), ("cli", &cli), ("tsc", &tsc)] {
        a.validate_scoped(&snap, &all)
            .unwrap_or_else(|d| panic!("{name} rejected clean repo: {d:?}"));
    }

    let fp = find_sym(&snap, "formatPrice", "value").symbol_id.clone();
    let receipt = find_sym(&snap, "receiptLine", "value").symbol_id.clone();

    // Case 1: error on line 3 of `formatPrice`, after multi-byte + astral text in the file and symbol.
    let broken = with_body(&snap, &fp, BROKEN_FORMAT_PRICE);
    let check = ids(&[&fp]);
    let k_api = diag_keys(api.validate_scoped(&broken, &check));
    let k_cli = diag_keys(cli.validate_scoped(&broken, &check));
    let k_tsc = sym_lines(tsc.validate_scoped(&broken, &check));
    eprintln!("[DIFF] unicode: api={k_api:?} cli={k_cli:?} tsc={k_tsc:?}");
    assert!(
        k_api.contains(&(fp.clone(), 3, "TS2322".to_string())),
        "api: {k_api:?}"
    );
    assert_eq!(k_api, k_cli, "warm API vs cold CLI");
    assert_eq!(
        k_api
            .into_iter()
            .map(|(s, l, _)| (s, l))
            .collect::<BTreeSet<_>>(),
        k_tsc,
        "warm API vs tsc"
    );

    // Case 1b: error token at column 1 right after astral-plane emoji.
    let col1 = with_body(&snap, &fp, COL1_FORMAT_PRICE);
    let k_api = diag_keys(api.validate_scoped(&col1, &check));
    let k_cli = diag_keys(cli.validate_scoped(&col1, &check));
    let k_tsc = sym_lines(tsc.validate_scoped(&col1, &check));
    eprintln!("[DIFF] column-1 after emoji: api={k_api:?} cli={k_cli:?} tsc={k_tsc:?}");
    assert!(
        k_api.contains(&(fp.clone(), 3, "TS2304".to_string())),
        "api: {k_api:?}"
    );
    assert_eq!(k_api, k_cli, "warm API vs cold CLI (column 1)");
    assert_eq!(
        k_api
            .into_iter()
            .map(|(s, l, _)| (s, l))
            .collect::<BTreeSet<_>>(),
        k_tsc,
        "warm API vs tsc (column 1)"
    );

    // Case 1c: syntax error.
    let syntax = with_body(&snap, &fp, SYNTAX_FORMAT_PRICE);
    let k_api = diag_keys(api.validate_scoped(&syntax, &check));
    let k_cli = diag_keys(cli.validate_scoped(&syntax, &check));
    let k_tsc = sym_lines(tsc.validate_scoped(&syntax, &check));
    eprintln!("[DIFF] syntax: api={k_api:?} cli={k_cli:?} tsc={k_tsc:?}");
    assert!(
        k_api.iter().any(|(s, l, _)| s == &fp && *l == 3),
        "api: {k_api:?}"
    );
    assert_eq!(k_api, k_cli, "warm API vs cold CLI (syntax)");
    assert_eq!(
        k_api
            .into_iter()
            .map(|(s, l, _)| (s, l))
            .collect::<BTreeSet<_>>(),
        k_tsc,
        "warm API vs tsc (syntax)"
    );

    // Case 2: only the unchanged caller is checked; the error comes from the changed dependency.
    let dep_changed = with_body(&snap, &fp, STRING_FORMAT_PRICE);
    let check = ids(&[&receipt]);
    let k_api = diag_keys(api.validate_scoped(&dep_changed, &check));
    let k_cli = diag_keys(cli.validate_scoped(&dep_changed, &check));
    let k_tsc = sym_lines(tsc.validate_scoped(&dep_changed, &check));
    eprintln!("[DIFF] dependency: api={k_api:?} cli={k_cli:?} tsc={k_tsc:?}");
    assert!(
        k_api.iter().any(|(s, l, _)| s == &receipt && *l == 2),
        "api: {k_api:?}"
    );
    assert_eq!(k_api, k_cli, "warm API vs cold CLI (dependency)");
    assert_eq!(
        k_api
            .into_iter()
            .map(|(s, l, _)| (s, l))
            .collect::<BTreeSet<_>>(),
        k_tsc,
        "warm API vs tsc (dependency)"
    );

    let _ = fs::remove_dir_all(&tmp);
}

/// One warm session must never serve stale results: valid → broken → valid → broken on the same
/// file, a caller broken through a changed dependency, and slices that add/remove overlay files.
#[test]
fn warm_tsgo_session_never_serves_stale_results() {
    let tmp = std::env::temp_dir().join(format!("sace_ws2_tsstale_{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    write_unicode_fixture(&tmp);
    let api = spawn_ts("tsgo", &[("SACE_TSGO_MODE", "api-only")]);
    let snap = api.import_repo(tmp.to_str().unwrap()).unwrap();
    let fp = find_sym(&snap, "formatPrice", "value").symbol_id.clone();
    let receipt = find_sym(&snap, "receiptLine", "value").symbol_id.clone();
    let total = find_sym(&snap, "checkoutTotal", "value").symbol_id.clone();
    let broken = with_body(&snap, &fp, BROKEN_FORMAT_PRICE);
    let check_fp = ids(&[&fp]);

    for round in 0..2 {
        api.validate_scoped(&snap, &check_fp)
            .unwrap_or_else(|d| panic!("round {round}: valid rejected: {d:?}"));
        let k = diag_keys(api.validate_scoped(&broken, &check_fp));
        assert!(
            k.contains(&(fp.clone(), 3, "TS2322".to_string())),
            "round {round}: broken accepted/mismapped: {k:?}"
        );
    }

    // Caller unchanged, dependency changed → reject; dependency restored → accept.
    let dep_changed = with_body(&snap, &fp, STRING_FORMAT_PRICE);
    let check_receipt = ids(&[&receipt]);
    api.validate_scoped(&snap, &check_receipt).unwrap();
    assert!(
        api.validate_scoped(&dep_changed, &check_receipt).is_err(),
        "stale dependency accepted"
    );
    api.validate_scoped(&snap, &check_receipt).unwrap();

    // Slices differ per check set (Rust sends only the closure): files appear and disappear.
    let check_total = ids(&[&total]);
    api.validate_scoped(&snap, &check_total).unwrap();
    assert!(api.validate_scoped(&broken, &check_fp).is_err());
    api.validate_scoped(&snap, &check_total).unwrap();
    let all: BTreeSet<SymbolId> = snap.symbols.keys().cloned().collect();
    api.validate_scoped(&snap, &all).unwrap();
    assert!(api.validate_scoped(&broken, &all).is_err());
    api.validate_scoped(&snap, &all).unwrap();

    let _ = fs::remove_dir_all(&tmp);
}

fn write_monorepo_fixture(dir: &Path, compiler_options: &str) {
    let _ = fs::remove_dir_all(dir);
    fs::create_dir_all(dir.join("shared")).unwrap();
    fs::create_dir_all(dir.join("pkg")).unwrap();
    fs::write(
        dir.join("tsconfig.json"),
        format!(r#"{{ "compilerOptions": {compiler_options} }}"#),
    )
    .unwrap();
    fs::write(
        dir.join("shared/util.ts"),
        "export function rate(): number {\n  return 0.2;\n}\n",
    )
    .unwrap();
    fs::write(
        dir.join("pkg/calc.ts"),
        "import { rate } from \"../shared/util.js\";\n\nexport function taxed(x: number): number {\n  const r: number = rate();\n  return x * r;\n}\n",
    )
    .unwrap();
    fs::write(
        dir.join("pkg/report.ts"),
        "import { taxed } from \"./calc.js\";\n\nexport function report(x: number): string {\n  return taxed(x).toFixed(2);\n}\n",
    )
    .unwrap();
}

const MONOREPO_OPTIONS: &str = r#"{ "target": "ES2022", "module": "NodeNext", "moduleResolution": "NodeNext", "strict": true }"#;

/// Monorepo overlay mode (`rootDirs` fallback to the real workspace): an edit to a real workspace
/// file OUTSIDE the imported slice must be seen by the warm session, exactly like a cold CLI run;
/// alternating check sets (the config `files` list changes) and broken edits never go stale.
#[test]
fn warm_tsgo_session_sees_external_workspace_edits() {
    let tmp = std::env::temp_dir().join(format!("sace_ws2_tsenv_{}", std::process::id()));
    write_monorepo_fixture(&tmp, MONOREPO_OPTIONS);

    let api = spawn_ts("tsgo", &[("SACE_TSGO_MODE", "api-only")]);
    let cli = spawn_ts("tsgo", &[("SACE_TSGO_MODE", "cli")]);
    let snap = api.import_repo(tmp.join("pkg").to_str().unwrap()).unwrap();
    let _ = cli.import_repo(tmp.join("pkg").to_str().unwrap()).unwrap();
    let taxed = find_sym(&snap, "taxed", "value").symbol_id.clone();
    let report = find_sym(&snap, "report", "value").symbol_id.clone();
    let check_taxed = ids(&[&taxed]);
    let check_report = ids(&[&report]);
    for (name, a) in [("api", &api), ("cli", &cli)] {
        a.validate_scoped(&snap, &check_taxed)
            .unwrap_or_else(|d| panic!("{name} rejected clean: {d:?}"));
        a.validate_scoped(&snap, &check_report)
            .unwrap_or_else(|d| panic!("{name} rejected clean: {d:?}"));
    }

    // Edit the real workspace file behind SACE's back.
    fs::write(
        tmp.join("shared/util.ts"),
        "export function rate(): string {\n  return \"0.2\";\n}\n",
    )
    .unwrap();
    let k_api = diag_keys(api.validate_scoped(&snap, &check_taxed));
    let k_cli = diag_keys(cli.validate_scoped(&snap, &check_taxed));
    eprintln!("[DIFF] external edit: api={k_api:?} cli={k_cli:?}");
    assert!(
        k_api.iter().any(|(s, l, _)| s == &taxed && *l == 2),
        "warm session missed external edit: {k_api:?}"
    );
    assert_eq!(k_api, k_cli);
    fs::write(
        tmp.join("shared/util.ts"),
        "export function rate(): number {\n  return 0.2;\n}\n",
    )
    .unwrap();
    api.validate_scoped(&snap, &check_taxed)
        .unwrap_or_else(|d| panic!("api stale after revert: {d:?}"));

    // Broken edit in `taxed` returning a string: checking `report` (other file) must see it too.
    let broken = with_body(
        &snap,
        &taxed,
        "export function taxed(x: number): string {\n  return String(x);\n}",
    );
    for round in 0..2 {
        let k_api = diag_keys(api.validate_scoped(&broken, &check_report));
        let k_cli = diag_keys(cli.validate_scoped(&broken, &check_report));
        assert!(
            !k_api.is_empty(),
            "round {round}: broken dependency accepted: {k_api:?}"
        );
        assert_eq!(
            k_api, k_cli,
            "round {round}: api vs cli (monorepo dependency)"
        );
        api.validate_scoped(&snap, &check_taxed).unwrap();
        api.validate_scoped(&snap, &check_report).unwrap();
    }

    // Latency in monorepo mode (`invalidateAll` every call), one edit per iteration.
    let iters: u32 = 6;
    let edits: Vec<Snapshot> = (0..iters)
        .map(|i| with_body(&snap, &taxed, &format!("export function taxed(x: number): number {{\n  const r: number = rate();\n  return x * r + {i};\n}}")))
        .collect();
    let mut avg = BTreeMap::new();
    for (name, a) in [("api", &api), ("cli", &cli)] {
        let t = crate::bench_timer();
        for e in &edits {
            a.validate_scoped(e, &check_report)
                .unwrap_or_else(|d| panic!("{name}: {d:?}"));
        }
        avg.insert(name, (t.elapsed() / iters).as_secs_f64() * 1000.0);
    }
    eprintln!(
        "[BENCH] monorepo overlay (invalidateAll) validate_scoped, 1 edit/iter: tsgo warm API = {:.1} ms, tsgo cold CLI = {:.1} ms",
        avg["api"], avg["cli"]
    );

    let _ = fs::remove_dir_all(&tmp);
}

/// FAIL-CLOSED on the warm path: config / options / global errors from the workspace tsconfig
/// reject with `__tsconfig__` exactly like the cold CLI, never pass silently.
#[test]
fn warm_tsgo_config_errors_fail_closed_like_cli() {
    for (tag, options) in [
        (
            "unknown_option",
            r#"{ "target": "ES2022", "module": "NodeNext", "moduleResolution": "NodeNext", "strict": true, "notARealCompilerOption": true }"#,
        ),
        (
            "missing_types",
            r#"{ "target": "ES2022", "module": "NodeNext", "moduleResolution": "NodeNext", "strict": true, "types": ["sace-does-not-exist"] }"#,
        ),
        (
            "bad_module_combo",
            r#"{ "target": "ES2022", "module": "NodeNext", "moduleResolution": "bundler", "strict": true }"#,
        ),
    ] {
        let tmp = std::env::temp_dir().join(format!("sace_ws2_tscfg_{tag}_{}", std::process::id()));
        write_monorepo_fixture(&tmp, options);
        let api = spawn_ts("tsgo", &[("SACE_TSGO_MODE", "api-only")]);
        let cli = spawn_ts("tsgo", &[("SACE_TSGO_MODE", "cli")]);
        let snap = api.import_repo(tmp.join("pkg").to_str().unwrap()).unwrap();
        let _ = cli.import_repo(tmp.join("pkg").to_str().unwrap()).unwrap();
        let check = ids(&[&find_sym(&snap, "taxed", "value").symbol_id]);
        let k_api = diag_keys(api.validate_scoped(&snap, &check));
        let k_cli = diag_keys(cli.validate_scoped(&snap, &check));
        eprintln!("[DIFF] config {tag}: api={k_api:?} cli={k_cli:?}");
        assert!(
            k_api.iter().any(|(s, _, _)| s == "__tsconfig__"),
            "{tag}: warm session must fail closed: {k_api:?}"
        );
        assert_eq!(k_api, k_cli, "{tag}: api vs cli");
        let _ = fs::remove_dir_all(&tmp);
    }
}

/// Killing the warm `tsgo --api` server mid-session: the SAME call falls back to the cold CLI and
/// still returns exact diagnostics; later calls keep working.
// Kills the warm server with `pkill -f`, which Windows lacks.
#[cfg(unix)]
#[test]
fn warm_tsgo_server_crash_falls_back_to_cli() {
    let token = format!("sace_ws2_tskill_{}", std::process::id());
    let base = std::env::temp_dir().join(&token);
    let _ = fs::remove_dir_all(&base);
    fs::create_dir_all(&base).unwrap();
    let repo = base.join("repo");
    write_unicode_fixture(&repo);

    // Private TMPDIR so the server's `--cwd <overlay dir>` argv contains a unique token to kill.
    let adapter = spawn_ts("tsgo", &[("TMPDIR", base.to_str().unwrap())]);
    let snap = adapter.import_repo(repo.to_str().unwrap()).unwrap();
    let fp = find_sym(&snap, "formatPrice", "value").symbol_id.clone();
    let check = ids(&[&fp]);
    adapter.validate_scoped(&snap, &check).unwrap();

    let killed = std::process::Command::new("pkill")
        .args(["-f", &format!("tsgo --api --cwd .*{token}")])
        .status()
        .unwrap();
    assert!(
        killed.success(),
        "no warm tsgo --api server was running for this adapter"
    );
    std::thread::sleep(std::time::Duration::from_millis(100));

    let broken = with_body(&snap, &fp, BROKEN_FORMAT_PRICE);
    let k = diag_keys(adapter.validate_scoped(&broken, &check));
    assert!(
        k.contains(&(fp.clone(), 3, "TS2322".to_string())),
        "fallback diagnostics wrong: {k:?}"
    );
    assert!(
        !k.iter().any(|(s, _, _)| s == "__adapter__"),
        "fallback leaked adapter error: {k:?}"
    );
    adapter.validate_scoped(&snap, &check).unwrap();
    assert!(adapter.validate_scoped(&broken, &check).is_err());

    let _ = fs::remove_dir_all(&base);
}

/// Warm `validate_scoped` latency with a real edit every iteration: warm API vs cold CLI vs tsc.
#[test]
fn warm_tsgo_validate_scoped_latency_benchmark() {
    let tmp = std::env::temp_dir().join(format!("sace_ws2_tsbench_{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    write_unicode_fixture(&tmp);
    let api = spawn_ts("tsgo", &[("SACE_TSGO_MODE", "api-only")]);
    let cli = spawn_ts("tsgo", &[("SACE_TSGO_MODE", "cli")]);
    let tsc = spawn_ts("tsc", &[]);
    let snap = api.import_repo(tmp.to_str().unwrap()).unwrap();
    let _ = cli.import_repo(tmp.to_str().unwrap()).unwrap();
    let _ = tsc.import_repo(tmp.to_str().unwrap()).unwrap();
    let fp = find_sym(&snap, "formatPrice", "value").symbol_id.clone();
    let all: BTreeSet<SymbolId> = snap.symbols.keys().cloned().collect();

    let iters: u32 = 8;
    let edits: Vec<Snapshot> = (0..iters)
        .map(|i| {
            with_body(
                &snap,
                &fp,
                &format!(
                    "export function formatPrice(cents: number): string {{\n  const label = \"Prix total — € #{i}\";\n  return `${{label}} ${{(cents / 100).toFixed(2)}}`;\n}}"
                ),
            )
        })
        .collect();

    let mut avg = BTreeMap::new();
    for (name, a) in [("api", &api), ("cli", &cli), ("tsc", &tsc)] {
        a.validate_scoped(&snap, &all).unwrap(); // warm-up (spawns/opens the warm session)
        let t = crate::bench_timer();
        for e in &edits {
            a.validate_scoped(e, &all)
                .unwrap_or_else(|d| panic!("{name}: {d:?}"));
        }
        avg.insert(name, (t.elapsed() / iters).as_secs_f64() * 1000.0);
    }
    eprintln!(
        "[BENCH] warm validate_scoped with 1 edit/iter (avg of {iters}): tsgo warm API = {:.1} ms, tsgo cold CLI = {:.1} ms, tsc = {:.1} ms",
        avg["api"], avg["cli"], avg["tsc"]
    );
    assert!(
        avg["api"] < avg["cli"],
        "warm API should beat a cold tsgo spawn: {avg:?}"
    );

    let _ = fs::remove_dir_all(&tmp);
}
