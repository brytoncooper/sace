//! Regression for issue #63: `rebase_tx` must never keep a stale pre-rebase clone of a sibling
//! that a mid-container `create_symbol` (`SymbolPlacement::Before` / `After`) only re-ranked.
//! Such rank-only writes carry `HEAD`'s latest record forward (a concurrent body edit survives,
//! a concurrent delete stays deleted), while a genuine concurrent double edit fails the rebase
//! closed with `CommitError::WriteConflict` and leaves the transaction untouched.

#![allow(
    clippy::expect_used,
    clippy::panic,
    reason = "integration-test helpers: a failed setup step IS a test failure"
)]

use sace_engine::commit::SymbolPlacement;
use sace_engine::{
    CommitEngine, CommitError, CompatClass, LanguageAdapter, MemoryStore, ObjectStore,
    SoundnessMode, TxId,
};
use sace_model::{
    Container, ContainerId, Contract, DependencyEdge, Diagnostic, ProjectedContainer, Snapshot,
    SymbolId, SymbolVersion,
};
use std::collections::{BTreeMap, BTreeSet};

const LANG: &str = "rust";
const CTR: &str = "ctr_src_lib";

/// Minimal body-derived adapter: the contract surface is the body, refs are kept as staged.
#[derive(Debug)]
struct BodyAdapter;

impl LanguageAdapter for BodyAdapter {
    fn language(&self) -> &str {
        LANG
    }
    fn soundness_mode(&self) -> SoundnessMode {
        SoundnessMode::StaticSound
    }
    fn compute_derived_writes(
        &self,
        _snapshot: &Snapshot,
        _writes: &BTreeMap<SymbolId, SymbolVersion>,
    ) -> BTreeMap<SymbolId, SymbolVersion> {
        BTreeMap::new()
    }
    fn classify_compat(&self, old: &Contract, new: &Contract) -> CompatClass {
        if old.contract_hash == new.contract_hash {
            CompatClass::Identical
        } else {
            CompatClass::Breaking
        }
    }
    fn impacted(&self, _snapshot: &Snapshot, _target: &SymbolId) -> BTreeSet<SymbolId> {
        BTreeSet::new()
    }
    fn validate_scoped(
        &self,
        _overlay_snapshot: &Snapshot,
        _to_check: &BTreeSet<SymbolId>,
    ) -> Result<(), Vec<Diagnostic>> {
        Ok(())
    }
    fn project_container(
        &self,
        snapshot: &Snapshot,
        container_id: &ContainerId,
    ) -> Result<ProjectedContainer, String> {
        let ctr = snapshot
            .containers
            .get(container_id)
            .ok_or("no container")?;
        let mut files = BTreeMap::new();
        files.insert(ctr.path_meta.clone(), String::new());
        Ok(ProjectedContainer {
            files,
            maps: BTreeMap::new(),
        })
    }
    fn analyze_symbol(
        &self,
        _overlay_snapshot: &Snapshot,
        symbol: &SymbolVersion,
    ) -> Result<(BTreeSet<DependencyEdge>, Contract), String> {
        Ok((
            symbol.refs.clone(),
            Contract::new(LANG, symbol.body.clone()),
        ))
    }
}

fn symbol(id: &str, body: &str, order_rank: u64) -> SymbolVersion {
    let mut sv = SymbolVersion {
        symbol_id: id.into(),
        alive: true,
        language: LANG.into(),
        kind: "function".into(),
        display_name: id.into(),
        namespace: "value".into(),
        container_id: CTR.into(),
        parent_id: None,
        visibility: "pub".into(),
        body: body.into(),
        doc: String::new(),
        contract: Contract::new(LANG, body),
        refs: BTreeSet::new(),
        order_rank,
        body_hash: String::new(),
        version_hash: String::new(),
        body_commit: String::new(),
        meta_commit: String::new(),
        last_commit: String::new(),
        sym_ver: 0,
        source_line: None,
    };
    sv.rehash();
    sv
}

/// One Rust module (`src/lib.rs`) holding `fn <id>() {}` for every id, at ranks 1, 2, 3, ...
fn store_with(ids: &[&str]) -> MemoryStore {
    let mut syms = BTreeMap::new();
    for (rank, id) in (1..).zip(ids) {
        syms.insert(
            (*id).to_string(),
            symbol(id, &format!("fn {id}() {{}}"), rank),
        );
    }
    let mut ctrs = BTreeMap::new();
    ctrs.insert(
        CTR.to_string(),
        Container::new(CTR, LANG, "module", "src/lib.rs", false),
    );
    MemoryStore::init_with_root(Snapshot::from_maps(syms, ctrs), "main").0
}

/// `a`, `b`, `c` at ranks 1, 2, 3.
fn root_store() -> MemoryStore {
    store_with(&["a", "b", "c"])
}

/// The record of `id` at `HEAD` of `main` (a tombstone or `None` once deleted).
fn head_symbol(store: &MemoryStore, id: &str) -> Option<SymbolVersion> {
    let cid = store.get_ref("main").expect("main ref");
    let snap = store.get_commit(&cid).expect("head commit").snapshot_id;
    store
        .get_symbol_in_snapshot(&snap, id)
        .expect("symbol lookup")
}

/// Another agent concurrently rewrites `id` (`Some(body)`) or deletes it (`None`) and commits.
fn concurrent_commit(store: &mut MemoryStore, id: &str, body: Option<&str>) {
    let adapter = BodyAdapter;
    let mut engine = CommitEngine::new(2);
    let tx = engine.begin_tx(store, "other", "main").expect("begin_tx");
    let current = head_symbol(store, id).expect("symbol is live at HEAD");
    let next = match body {
        Some(b) => {
            let mut next = current;
            next.body = b.into();
            next
        }
        None => current.deleted(),
    };
    engine
        .stage_write(&*store, &adapter, tx, next, BTreeSet::new())
        .expect("stage concurrent write");
    engine
        .commit(store, &adapter, tx)
        .expect("concurrent commit");
}

/// The inserting agent places `n` immediately before `b`, which re-ranks `b` and `c` (rank-only
/// sibling writes, issue #63's trigger).
fn place_n_before_b(engine: &mut CommitEngine, store: &mut MemoryStore) -> TxId {
    let tx = engine
        .begin_tx(store, "inserter", "main")
        .expect("begin_tx");
    engine
        .stage_create_symbol_placed(
            &*store,
            &BodyAdapter,
            tx,
            symbol("n", "fn n() {}", 0),
            None,
            &SymbolPlacement::Before("b".into()),
        )
        .expect("place n before b");
    let writes = &engine.active_tx(tx).expect("tx").writes;
    assert!(
        writes.contains_key("b") && writes.contains_key("c"),
        "b and c must be staged as rank-only re-ranks: {:?}",
        writes.keys().collect::<Vec<_>>()
    );
    tx
}

/// `(id, body, order_rank)` of every staged write: what a rejected rebase must leave untouched.
fn staged_summary(engine: &CommitEngine, tx: TxId) -> Vec<(SymbolId, String, u64)> {
    engine
        .active_tx(tx)
        .expect("tx is open")
        .writes
        .values()
        .map(|sv| (sv.symbol_id.clone(), sv.body.clone(), sv.order_rank))
        .collect()
}

#[test]
fn rebase_carries_concurrent_sibling_edits_through_a_rank_only_rerank() {
    let adapter = BodyAdapter;
    let mut store = root_store();
    let mut engine = CommitEngine::new(2);
    let tx = place_n_before_b(&mut engine, &mut store);

    concurrent_commit(&mut store, "c", Some("fn c() { first_edit(); }"));
    let report = engine
        .rebase_tx(&mut store, &adapter, tx)
        .expect("a rank-only re-rank never fails the rebase");
    assert!(
        !report.conflicting_symbols.contains(&"c".to_string()),
        "a rank-only re-rank is not a conflict: {report:?}"
    );
    assert_eq!(
        engine.active_tx(tx).expect("tx").writes["c"].body,
        "fn c() { first_edit(); }",
        "rebase kept a stale pre-rebase clone of the re-ranked sibling"
    );

    // A second concurrent edit and rebase is carried forward as well.
    concurrent_commit(&mut store, "c", Some("fn c() { second_edit(); }"));
    let report = engine
        .rebase_tx(&mut store, &adapter, tx)
        .expect("second rebase_tx");
    assert!(
        !report.conflicting_symbols.contains(&"c".to_string()),
        "{report:?}"
    );

    engine.commit(&mut store, &adapter, tx).expect("commit");
    let c = head_symbol(&store, "c").expect("c is live");
    assert_eq!(
        c.body, "fn c() { second_edit(); }",
        "commit reverted a concurrent edit"
    );
    let rank = |id: &str| head_symbol(&store, id).expect("live").order_rank;
    assert!(
        rank("a") < rank("n") && rank("n") < rank("b") && rank("b") < rank("c"),
        "projection order must be a < n < b < c"
    );
}

#[test]
fn rebase_never_resurrects_a_concurrently_deleted_rank_only_sibling() {
    let adapter = BodyAdapter;
    let mut store = root_store();
    let mut engine = CommitEngine::new(2);
    let tx = place_n_before_b(&mut engine, &mut store);

    concurrent_commit(&mut store, "c", None);
    let report = engine
        .rebase_tx(&mut store, &adapter, tx)
        .expect("rebase_tx");
    assert!(
        !report.conflicting_symbols.contains(&"c".to_string()),
        "{report:?}"
    );
    engine.commit(&mut store, &adapter, tx).expect("commit");
    assert!(
        head_symbol(&store, "c").is_none_or(|c| !c.alive),
        "a concurrently deleted sibling was resurrected by a rank-only re-rank"
    );
    assert_eq!(
        head_symbol(&store, "n").expect("n is live").body,
        "fn n() {}"
    );
}

/// Issue #63's Rust report at scale: one mid-file insert re-ranks every later sibling, three other
/// agents each edit a different shifted sibling and commit, and the inserter rebases after each.
/// Every concurrent edit must survive the inserter's commit.
#[test]
fn rebase_preserves_every_concurrent_edit_across_many_shifted_siblings() {
    let adapter = BodyAdapter;
    let ids: Vec<String> = (0..24).map(|i| format!("s{i:02}")).collect();
    let id_refs: Vec<&str> = ids.iter().map(String::as_str).collect();
    let mut store = store_with(&id_refs);
    let mut engine = CommitEngine::new(2);
    let tx = engine
        .begin_tx(&mut store, "inserter", "main")
        .expect("begin_tx");
    engine
        .stage_create_symbol_placed(
            &store,
            &adapter,
            tx,
            symbol("n", "fn n() {}", 0),
            None,
            &SymbolPlacement::After("s00".into()),
        )
        .expect("place n after s00");
    let shifted = engine.active_tx(tx).expect("tx").writes.len() - 1;
    assert_eq!(
        shifted, 23,
        "the mid-file insert re-ranks every later sibling"
    );

    let edited = ["s03", "s11", "s23"];
    for id in edited {
        concurrent_commit(
            &mut store,
            id,
            Some(&format!("fn {id}() {{ concurrent(); }}")),
        );
        let report = engine
            .rebase_tx(&mut store, &adapter, tx)
            .expect("rank-only siblings never fail the rebase");
        assert!(report.conflicting_symbols.is_empty(), "{report:?}");
    }
    engine.commit(&mut store, &adapter, tx).expect("commit");

    for id in edited {
        assert_eq!(
            head_symbol(&store, id).expect("live").body,
            format!("fn {id}() {{ concurrent(); }}"),
            "the inserter's commit reverted a concurrent edit of {id}"
        );
    }
    let rank = |id: &str| head_symbol(&store, id).expect("live").order_rank;
    assert!(rank("s00") < rank("n") && rank("n") < rank("s01"));
    for pair in ids.windows(2).skip(1) {
        assert!(
            rank(&pair[0]) < rank(&pair[1]),
            "{} must still sort before {}",
            pair[0],
            pair[1]
        );
    }
}

#[test]
fn rebase_fails_closed_on_a_genuine_double_edit_of_a_reranked_sibling() {
    let adapter = BodyAdapter;
    let mut store = root_store();
    let mut engine = CommitEngine::new(2);
    let tx = place_n_before_b(&mut engine, &mut store);

    // This tx ALSO genuinely edits the re-ranked `c`: that is a real edit, not rank-only.
    let mut mine = engine.active_tx(tx).expect("tx").writes["c"].clone();
    mine.body = "fn c() { mine(); }".into();
    engine
        .stage_write(&store, &adapter, tx, mine, BTreeSet::new())
        .expect("edit c");
    let base_commit = engine.active_tx(tx).expect("tx").base_commit.clone();
    let base_snapshot = engine.active_tx(tx).expect("tx").base_snapshot_id.clone();
    let staged = staged_summary(&engine, tx);

    concurrent_commit(&mut store, "c", Some("fn c() { theirs(); }"));
    for attempt in 0..2 {
        match engine.rebase_tx(&mut store, &adapter, tx) {
            Err(CommitError::WriteConflict(ids)) => assert_eq!(
                ids,
                vec!["c".to_string()],
                "attempt {attempt}: only the double-edited c conflicts (b is rank-only)"
            ),
            other => panic!(
                "attempt {attempt}: a concurrent double edit must fail the rebase closed, got {other:?}"
            ),
        }
        let tx_now = engine
            .active_tx(tx)
            .expect("a rejected rebase keeps the tx open");
        assert_eq!(tx_now.base_commit, base_commit, "the base must not advance");
        assert_eq!(tx_now.base_snapshot_id, base_snapshot);
        assert_eq!(
            staged_summary(&engine, tx),
            staged,
            "a rejected rebase must leave every staged write untouched"
        );
    }

    let err = engine
        .commit(&mut store, &adapter, tx)
        .expect_err("commit must not overwrite HEAD's concurrent edit");
    assert!(matches!(err, CommitError::WriteConflict(_)), "{err}");
    assert_eq!(
        head_symbol(&store, "c").expect("c is live").body,
        "fn c() { theirs(); }",
        "HEAD's concurrent edit must survive"
    );
    assert!(
        head_symbol(&store, "n").is_none(),
        "the rejected tx landed nothing"
    );
}

#[test]
fn rebase_fails_closed_on_a_plain_concurrent_double_edit() {
    let adapter = BodyAdapter;
    let mut store = root_store();
    let mut engine = CommitEngine::new(2);
    let tx = engine
        .begin_tx(&mut store, "editor", "main")
        .expect("begin_tx");
    let mut mine = head_symbol(&store, "b").expect("b is live");
    mine.body = "fn b() { mine(); }".into();
    engine
        .stage_write(&store, &adapter, tx, mine, BTreeSet::new())
        .expect("edit b");

    concurrent_commit(&mut store, "b", Some("fn b() { theirs(); }"));
    let err = engine
        .rebase_tx(&mut store, &adapter, tx)
        .expect_err("a concurrent double edit must fail the rebase closed");
    assert_eq!(err, CommitError::WriteConflict(vec!["b".to_string()]));
    assert!(
        engine.active_tx(tx).is_some(),
        "a rejected rebase keeps the tx open"
    );
    assert!(
        engine.commit(&mut store, &adapter, tx).is_err(),
        "commit must not overwrite HEAD's concurrent edit"
    );
    assert_eq!(
        head_symbol(&store, "b").expect("b is live").body,
        "fn b() { theirs(); }"
    );
}

/// The reverse order: this tx genuinely edits `c`, then ANOTHER agent's mid-file insert lands
/// first and only re-ranks `c` on `HEAD`. That is not a double edit: the rebase keeps this tx's
/// edit at `HEAD`'s new position instead of failing.
#[test]
fn rebase_keeps_own_edit_when_head_only_reranked_the_symbol() {
    let adapter = BodyAdapter;
    let mut store = root_store();
    let mut engine = CommitEngine::new(2);
    let tx = engine
        .begin_tx(&mut store, "editor", "main")
        .expect("begin_tx");
    let mut mine = head_symbol(&store, "c").expect("c is live");
    mine.body = "fn c() { mine(); }".into();
    engine
        .stage_write(&store, &adapter, tx, mine, BTreeSet::new())
        .expect("edit c");

    let mut inserter = CommitEngine::new(2);
    let insert_tx = place_n_before_b(&mut inserter, &mut store);
    inserter
        .commit(&mut store, &adapter, insert_tx)
        .expect("the insert lands first");

    let report = engine
        .rebase_tx(&mut store, &adapter, tx)
        .expect("HEAD only re-ranked c: not a double edit");
    assert!(report.conflicting_symbols.is_empty(), "{report:?}");
    engine.commit(&mut store, &adapter, tx).expect("commit");

    assert_eq!(
        head_symbol(&store, "c").expect("c is live").body,
        "fn c() { mine(); }"
    );
    let rank = |id: &str| head_symbol(&store, id).expect("live").order_rank;
    assert!(
        rank("a") < rank("n") && rank("n") < rank("b") && rank("b") < rank("c"),
        "the edit keeps HEAD's re-ranked position: a < n < b < c"
    );
}

/// A concurrent change that only re-analysed `c` on `HEAD` (new refs, same body and contract, as
/// `update_container_imports` re-stages members) is not a double edit: this tx's body edit of `c`
/// survives the rebase and the commit.
#[test]
fn rebase_keeps_own_edit_when_head_only_reanalysed_the_symbol() {
    let adapter = BodyAdapter;
    let mut store = root_store();
    let mut engine = CommitEngine::new(2);
    let tx = engine
        .begin_tx(&mut store, "editor", "main")
        .expect("begin_tx");
    let mut mine = head_symbol(&store, "c").expect("c is live");
    mine.body = "fn c() { mine(); }".into();
    engine
        .stage_write(&store, &adapter, tx, mine, BTreeSet::new())
        .expect("edit c");

    let mut other = CommitEngine::new(2);
    let other_tx = other
        .begin_tx(&mut store, "importer", "main")
        .expect("begin_tx");
    let mut reanalysed = head_symbol(&store, "c").expect("c is live");
    reanalysed.refs.insert(DependencyEdge {
        to: "a".into(),
        kind: sace_model::EdgeKind::Calls,
    });
    other
        .stage_write(&store, &adapter, other_tx, reanalysed, BTreeSet::new())
        .expect("stage refs-only change");
    other
        .commit(&mut store, &adapter, other_tx)
        .expect("refs-only change lands first");
    assert_eq!(
        head_symbol(&store, "c").expect("c is live").body,
        "fn c() {}",
        "HEAD changed only c's refs"
    );

    let report = engine
        .rebase_tx(&mut store, &adapter, tx)
        .expect("HEAD only re-analysed c: not a double edit");
    assert!(report.conflicting_symbols.is_empty(), "{report:?}");
    engine.commit(&mut store, &adapter, tx).expect("commit");
    assert_eq!(
        head_symbol(&store, "c").expect("c is live").body,
        "fn c() { mine(); }"
    );
}

/// This tx moves `c` to the front of the container (a rank-only write of its own); an unrelated
/// concurrent commit forces a rebase. The tx's own reorder must survive: `HEAD` never moved `c`.
#[test]
fn rebase_keeps_the_txs_own_reorder_when_head_did_not_move_the_symbol() {
    let adapter = BodyAdapter;
    let mut store = root_store();
    let mut engine = CommitEngine::new(2);
    let tx = engine
        .begin_tx(&mut store, "reorderer", "main")
        .expect("begin_tx");
    let mut moved = head_symbol(&store, "c").expect("c is live");
    moved.order_rank = 0;
    moved.rehash();
    engine
        .stage_write(
            &store,
            &adapter,
            tx,
            moved,
            BTreeSet::from([CTR.to_string()]),
        )
        .expect("move c to the front");

    concurrent_commit(&mut store, "a", Some("fn a() { unrelated(); }"));
    let report = engine
        .rebase_tx(&mut store, &adapter, tx)
        .expect("rebase_tx");
    assert!(report.conflicting_symbols.is_empty(), "{report:?}");
    assert_eq!(
        engine.active_tx(tx).expect("tx").writes["c"].order_rank,
        0,
        "the rebase discarded the tx's own reorder"
    );
    engine.commit(&mut store, &adapter, tx).expect("commit");
    let rank = |id: &str| head_symbol(&store, id).expect("live").order_rank;
    assert!(rank("c") < rank("a"), "c moved to the front");
    assert_eq!(
        head_symbol(&store, "a").expect("a is live").body,
        "fn a() { unrelated(); }"
    );
}
