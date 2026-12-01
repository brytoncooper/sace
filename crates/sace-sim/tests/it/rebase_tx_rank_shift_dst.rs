//! Seeded deterministic simulation for issue #63: `rebase_tx` over a mid-container
//! `create_symbol` (placed `Before` a sibling), which re-ranks every later sibling.
//!
//! Mirrors `proofs/SACE/RebaseTxRankShift.lean` and `models/rebase_tx_rank_shift.qnt` on the real
//! `CommitEngine` + `SqliteStore`. Per seed and per container shape (a Rust-like module and an
//! ordering-sensitive Markdown-like document), agent A inserts a symbol mid-container through
//! `stage_create_symbol_placed` (which stages position-only re-ranks of every follower as FULL
//! snapshots carrying their base bodies) and sometimes edits one body too. While A is open, agent B
//! commits a body edit of a sibling (usually one A re-ranked, sometimes the very symbol A edits)
//! and agent C may commit its own mid-container insert, in a seeded order. A then `rebase_tx`s and
//! commits. Checked against an oracle of expected bodies after EVERY commit:
//!
//! * zero lost HEAD edits: every shifted or untouched sibling keeps HEAD's latest body
//!   (`rebase_preserves_head_body_on_rank_shift`, `rebase_no_lost_head_edits`), and position-only
//!   shifts never raise a conflict (`rebase_trace_progress`);
//! * a same-symbol body race fails closed: A's commit is refused, HEAD keeps B's body and A's tx
//!   stays open (`rebase_body_conflict_fail_closed`);
//! * HEAD's sibling order survives and A's new member sorts before its anchor
//!   (`rebase_rank_order_unique`).
//!
//! Every interleaving class is counted and asserted non-zero, so the suite cannot pass vacuously.

use sace_engine::CommitEngine;
use sace_engine::commit::SymbolPlacement;
use sace_model::{Container, Snapshot, SymbolVersion};
use sace_sim::{MockAdapter, MockBody, SplitMix64, make_symbol};
use sace_store_sqlite::SqliteStore;
use std::collections::{BTreeMap, BTreeSet};

const SEEDS: u64 = 48;
const ROUNDS: usize = 3;

/// One container shape from the issue's two field reports.
#[derive(Clone, Copy, Debug)]
struct Shape {
    cid: &'static str,
    kind: &'static str,
    path: &'static str,
    ordering_sensitive: bool,
    salt: u64,
}

const SHAPES: [Shape; 2] = [
    Shape {
        cid: "ctr_rs",
        kind: "module",
        path: "crates/demo/src/test_runner.rs",
        ordering_sensitive: false,
        salt: 0x5253,
    },
    Shape {
        cid: "ctr_md",
        kind: "document",
        path: "docs/MAINTENANCE_SURFACE.md",
        ordering_sensitive: true,
        salt: 0x4d44,
    },
];

/// How often each interleaving class ran (asserted non-zero: no vacuous pass).
#[derive(Debug, Default)]
struct Coverage {
    shifted_sibling_head_edits: usize,
    same_symbol_races: usize,
    concurrent_inserts: usize,
    clean_rebased_commits: usize,
}

/// A mock body carrying one provenance tag (who wrote it, in which round).
fn tagged_body(tag: &str) -> MockBody {
    let mut b = MockBody::default();
    b.locals.insert(tag.to_string());
    b
}

fn tag_of(sv: &SymbolVersion) -> String {
    MockBody::decode(&sv.body)
        .locals
        .into_iter()
        .next()
        .unwrap_or_default()
}

fn new_symbol(sid: &str, cid: &str, tag: &str, rank: u64) -> SymbolVersion {
    make_symbol(sid, sid, "val", cid, "1.0", &tagged_body(tag), rank, None)
}

/// Live members of `cid` at HEAD in projection order `(order_rank, symbol_id)`.
fn head_members(store: &SqliteStore, cid: &str) -> Vec<SymbolVersion> {
    let (_, snap) = store.head_snapshot("main").unwrap();
    let mut out: Vec<SymbolVersion> = snap
        .live_symbols()
        .filter(|(_, sv)| sv.container_id == cid)
        .map(|(_, sv)| sv.clone())
        .collect();
    out.sort_by(|a, b| (a.order_rank, &a.symbol_id).cmp(&(b.order_rank, &b.symbol_id)));
    out
}

fn assert_head_matches_oracle(store: &SqliteStore, oracle: &BTreeMap<String, String>, ctx: &str) {
    let (_, snap) = store.head_snapshot("main").unwrap();
    let head: BTreeMap<String, String> = snap
        .live_symbols()
        .map(|(sid, sv)| (sid.clone(), tag_of(sv)))
        .collect();
    assert_eq!(
        &head, oracle,
        "{ctx}: HEAD bodies diverge from the oracle (a HEAD edit was lost)"
    );
}

/// Agent B: one committed body edit of `sid` on HEAD.
fn commit_body_edit(
    engine: &mut CommitEngine,
    store: &mut SqliteStore,
    adapter: &MockAdapter,
    sid: &str,
    tag: &str,
) {
    let tx = engine.begin_tx(store, "agent-B", "main").unwrap();
    let (_, snap) = store.head_snapshot("main").unwrap();
    let mut sv = snap.symbols[sid].clone();
    sv.body = tagged_body(tag).encode();
    engine
        .stage_write(&*store, adapter, tx, sv, BTreeSet::new())
        .unwrap();
    engine.commit(store, adapter, tx).unwrap();
}

/// Agent C: one committed mid-container insert of `sid` before `anchor`.
fn commit_placed_insert(
    engine: &mut CommitEngine,
    store: &mut SqliteStore,
    adapter: &MockAdapter,
    cid: &str,
    sid: &str,
    tag: &str,
    anchor: &str,
) {
    let tx = engine.begin_tx(store, "agent-C", "main").unwrap();
    engine
        .stage_create_symbol_placed(
            &*store,
            adapter,
            tx,
            new_symbol(sid, cid, tag, 0),
            None,
            &SymbolPlacement::Before(anchor.to_string()),
        )
        .unwrap();
    engine.commit(store, adapter, tx).unwrap();
}

#[expect(
    clippy::too_many_lines,
    reason = "one linear DST scenario: setup, agent A, concurrent agents B / C, rebase + checks"
)]
fn run_seed(seed: u64, shape: Shape, cov: &mut Coverage) {
    let adapter = MockAdapter::sound();
    let mut rng = SplitMix64::new(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ shape.salt);
    let n = 4 + rng.gen_range(6);
    let mut syms = BTreeMap::new();
    let mut oracle: BTreeMap<String, String> = BTreeMap::new();
    for i in 0..n {
        let sid = format!("{}_s{i}", shape.cid);
        let tag = format!("{sid}@base");
        syms.insert(
            sid.clone(),
            new_symbol(&sid, shape.cid, &tag, u64::try_from(i).unwrap()),
        );
        oracle.insert(sid, tag);
    }
    let mut ctrs = BTreeMap::new();
    ctrs.insert(
        shape.cid.to_string(),
        Container::new(
            shape.cid,
            "mock",
            shape.kind,
            shape.path,
            shape.ordering_sensitive,
        ),
    );
    let mut store = SqliteStore::open_in_memory(0).unwrap();
    store
        .ensure_root(Snapshot::from_maps(syms, ctrs), "main")
        .unwrap();
    let mut engine = CommitEngine::new(1);

    for round in 0..ROUNDS {
        let ctx = format!("seed {seed} `{}` round {round}", shape.path);
        let before_ids: Vec<String> = head_members(&store, shape.cid)
            .into_iter()
            .map(|sv| sv.symbol_id)
            .collect();

        // Agent A: `create_symbol` before a mid-container anchor (+ maybe one body edit).
        let tx_a = engine.begin_tx(&mut store, "agent-A", "main").unwrap();
        let anchor = before_ids[1 + rng.gen_range(before_ids.len() - 1)].clone();
        // `_z_` ids sort AFTER every `_s<i>` sibling, so a rank tie with the anchor fails the
        // placement check instead of passing on the `symbol_id` tie-break.
        let new_id = format!("{}_z_a{round}", shape.cid);
        let new_tag = format!("{new_id}@A");
        engine
            .stage_create_symbol_placed(
                &store,
                &adapter,
                tx_a,
                new_symbol(&new_id, shape.cid, &new_tag, 0),
                None,
                &SymbolPlacement::Before(anchor.clone()),
            )
            .unwrap_or_else(|e| panic!("{ctx}: placed create: {e:?}"));
        let shifted: Vec<String> = engine
            .active_tx(tx_a)
            .unwrap()
            .writes
            .keys()
            .filter(|sid| **sid != new_id)
            .cloned()
            .collect();
        assert!(
            shifted.contains(&anchor),
            "{ctx}: the anchor and its followers must be re-ranked"
        );
        for sid in &shifted {
            let staged = &engine.active_tx(tx_a).unwrap().writes[sid];
            assert_eq!(
                tag_of(staged),
                oracle[sid],
                "{ctx}: `{sid}` re-rank must be position-only"
            );
        }
        let a_edit =
            (rng.gen_range(3) == 0).then(|| before_ids[rng.gen_range(before_ids.len())].clone());
        if let Some(x) = &a_edit {
            let staged = engine.active_tx(tx_a).unwrap().writes.get(x).cloned();
            let mut sv = staged.unwrap_or_else(|| {
                let (_, snap) = store.head_snapshot("main").unwrap();
                snap.symbols[x].clone()
            });
            sv.body = tagged_body(&format!("{x}@A{round}")).encode();
            engine
                .stage_write(&store, &adapter, tx_a, sv, BTreeSet::new())
                .unwrap();
        }

        // Concurrent agents B (sibling body edit) and C (own mid insert), seeded order.
        let b_target = if rng.gen_range(4) == 0 {
            before_ids[rng.gen_range(before_ids.len())].clone()
        } else if let Some(x) = a_edit.as_ref().filter(|_| rng.gen_bool()) {
            x.clone()
        } else {
            shifted[rng.gen_range(shifted.len())].clone()
        };
        let b_tag = format!("{b_target}@B{round}");
        let race = a_edit.as_ref() == Some(&b_target);
        if shifted.contains(&b_target) && !race {
            cov.shifted_sibling_head_edits += 1;
        }
        let c_insert = rng.gen_bool();
        let c_first = rng.gen_bool();
        let c_id = format!("{}_z_c{round}", shape.cid);
        let c_tag = format!("{c_id}@C");
        for step in 0..2 {
            if (step == 0) == c_first {
                if !c_insert {
                    continue;
                }
                let current = head_members(&store, shape.cid);
                let c_anchor = current[1 + rng.gen_range(current.len() - 1)]
                    .symbol_id
                    .clone();
                commit_placed_insert(
                    &mut engine,
                    &mut store,
                    &adapter,
                    shape.cid,
                    &c_id,
                    &c_tag,
                    &c_anchor,
                );
                oracle.insert(c_id.clone(), c_tag.clone());
                cov.concurrent_inserts += 1;
            } else {
                commit_body_edit(&mut engine, &mut store, &adapter, &b_target, &b_tag);
                oracle.insert(b_target.clone(), b_tag.clone());
            }
            assert_head_matches_oracle(&store, &oracle, &ctx);
        }

        // Agent A: rebase over B / C, then commit.
        let rebase = engine.rebase_tx(&mut store, &adapter, tx_a);
        if race {
            cov.same_symbol_races += 1;
            let committed = engine.commit(&mut store, &adapter, tx_a);
            assert!(
                committed.is_err(),
                "{ctx}: A and B both edited `{b_target}`; the commit must fail closed \
                 (rebase: {rebase:?})"
            );
            assert!(
                engine.active_tx(tx_a).is_some(),
                "{ctx}: a refused commit keeps the tx open"
            );
            engine.abort(&mut store, tx_a).unwrap();
            assert_head_matches_oracle(&store, &oracle, &ctx);
            continue;
        }
        let report = rebase.unwrap_or_else(|e| panic!("{ctx}: rebase_tx: {e:?}"));
        assert!(
            report.conflicting_symbols.is_empty(),
            "{ctx}: position-only shifts must not conflict: {:?}",
            report.conflicting_symbols
        );
        engine
            .commit(&mut store, &adapter, tx_a)
            .unwrap_or_else(|e| panic!("{ctx}: rebased commit refused: {e:?}"));
        cov.clean_rebased_commits += 1;
        oracle.insert(new_id.clone(), new_tag);
        if let Some(x) = &a_edit {
            oracle.insert(x.clone(), format!("{x}@A{round}"));
        }
        assert_head_matches_oracle(&store, &oracle, &ctx);

        let after: Vec<String> = head_members(&store, shape.cid)
            .into_iter()
            .map(|sv| sv.symbol_id)
            .collect();
        let pos = |sid: &str| after.iter().position(|x| x == sid).unwrap();
        assert!(
            pos(&new_id) < pos(&anchor),
            "{ctx}: `{new_id}` must sort before its anchor `{anchor}`: {after:?}"
        );
        let kept: Vec<&String> = after
            .iter()
            .filter(|sid| before_ids.contains(*sid))
            .collect();
        let expected: Vec<&String> = before_ids.iter().collect();
        assert_eq!(kept, expected, "{ctx}: HEAD's sibling order must survive");
    }
}

#[test]
fn rebase_tx_rank_shift_dst_rust_and_markdown_containers() {
    for shape in SHAPES {
        let mut cov = Coverage::default();
        for seed in 0..SEEDS {
            run_seed(seed, shape, &mut cov);
        }
        assert!(
            cov.shifted_sibling_head_edits > 0
                && cov.same_symbol_races > 0
                && cov.concurrent_inserts > 0
                && cov.clean_rebased_commits > 0,
            "`{}`: vacuous DST coverage {cov:?}",
            shape.path
        );
    }
}
