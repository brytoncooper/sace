//! Seeded deterministic simulation for issue #278: the scope key is
//! `(container_id, parent_id, namespace, display_name)`.
//!
//! Mirrors `models/commit.qnt` (`sameScopeKey`, `bugScopeIgnoresParent`, `bugScopeSkipsMembers`,
//! `obsSameNameDiffParent`) and `proofs/SACE/Commit.lean` (`noScopeCollision_of_distinct_parents`)
//! on the real `CommitEngine` + `MergeEngine` over a `SqliteStore`. One Rust-like module
//! (`axum/src/util.rs`) holds two `impl` blocks that both own a `new` method. Per seed:
//!
//! * **commit rounds:** two agents open txs on the same `HEAD` and each stage one write on a
//!   distinct symbol (a body edit, a rename to a pooled method name, a re-parent to the other
//!   `impl` or to the top level, or a create under a random parent), then commit in a seeded order;
//! * **merge rounds:** two branches forked from `main` each commit one such write and are merged
//!   back into `main` with `merge_into_ref`.
//!
//! Every outcome is checked against an independent oracle that compares the raw
//! `(container, parent, namespace, name)` tuples (never `ScopeKey`):
//!
//! * a write whose tuple is free both at its base and at `HEAD` MUST land (no false collision,
//!   the #278 regression: editing `PercentDecodedStr::new` next to `MapIntoResponse::new`);
//! * a write whose tuple is taken both at its base and at `HEAD` MUST be refused
//!   (`ScopeCollision` or Phase 1 `ValidationFailed`), and the refused tx stays open;
//! * a merge is refused iff its union holds two live symbols with one tuple;
//! * after every step the global oracle (`MockAdapter::assert_global_valid`) holds on `HEAD`.
//!
//! Every interleaving class is counted and asserted non-zero, so the suite cannot pass vacuously.

use sace_engine::{
    CommitEngine, CommitError, MergeEngine, MergeOutcome, ObjectStore, PolicyContext,
};
use sace_model::{Container, Snapshot, SymbolVersion};
use sace_sim::{MockAdapter, MockBody, SplitMix64, make_symbol};
use sace_store_sqlite::SqliteStore;
use std::collections::{BTreeMap, BTreeSet};

const SEEDS: u64 = 40;
const COMMIT_ROUNDS: usize = 6;
const MERGE_ROUNDS: usize = 3;
const CTR: &str = "ctr_axum_util";
const NS: &str = "val";
const IMPLS: [&str; 2] = ["impl_percent_decoded_str", "impl_map_into_response"];
const NAMES: [&str; 3] = ["new", "open", "from_parts"];

/// `(container, parent, namespace, name)`: the oracle's own copy of the scope identity.
type Tuple = (String, Option<String>, String, String);

fn tuple(sv: &SymbolVersion) -> Tuple {
    (
        sv.container_id.clone(),
        sv.parent_id.clone(),
        sv.namespace.clone(),
        sv.display_name.clone(),
    )
}

/// A live symbol other than `except` (and not in `skip`) holding `t` in `snap`.
fn holder(snap: &Snapshot, t: &Tuple, except: &str, skip: &BTreeSet<String>) -> Option<String> {
    snap.live_symbols()
        .find(|(id, sv)| id.as_str() != except && !skip.contains(*id) && tuple(sv) == *t)
        .map(|(id, _)| id.clone())
}

#[derive(Default, Debug)]
struct Coverage {
    /// Edits / renames / creates that landed next to a same-named member of ANOTHER parent.
    landed_beside_other_parent: usize,
    /// Writes refused because the same parent already held the name.
    refused_same_parent: usize,
    /// Refusals only `HEAD` revealed (a concurrent create or rename took the tuple).
    refused_at_phase2: usize,
    /// Writes whose tuple was free at exactly one of base / `HEAD` (either outcome is legal).
    ambiguous: usize,
    merges_landed_beside_other_parent: usize,
    merges_refused_same_parent: usize,
}

fn head(store: &SqliteStore) -> Snapshot {
    let (_, snap) = store.head_snapshot("main").unwrap();
    snap
}

fn member(id: &str, name: &str, parent: Option<&str>, rank: u64) -> SymbolVersion {
    make_symbol(id, name, NS, CTR, "1.0", &MockBody::default(), rank, parent)
}

fn root() -> Snapshot {
    let mut syms = BTreeMap::new();
    for (rank, sv) in (1u64..).zip([
        member(IMPLS[0], "PercentDecodedStr", None, 0),
        member("percent_decoded_str_new", "new", Some(IMPLS[0]), 0),
        member(IMPLS[1], "MapIntoResponse", None, 0),
        member("map_into_response_new", "new", Some(IMPLS[1]), 0),
    ]) {
        let mut sv = sv;
        sv.order_rank = rank;
        sv.rehash();
        syms.insert(sv.symbol_id.clone(), sv);
    }
    let mut ctr = Container::new(CTR, "mock", "module", "axum/src/util.rs", false);
    ctr.members = syms.keys().cloned().collect();
    ctr.rehash();
    Snapshot::from_maps(syms, BTreeMap::from([(CTR.to_string(), ctr)]))
}

/// One random write on a member that is not in `taken` (a create when nothing is left to edit).
fn random_write(
    rng: &mut SplitMix64,
    snap: &Snapshot,
    taken: &BTreeSet<String>,
    fresh: &mut usize,
) -> SymbolVersion {
    let parents: Vec<Option<&str>> = vec![None, Some(IMPLS[0]), Some(IMPLS[1])];
    let parent = parents[rng.gen_range(parents.len())];
    let name = NAMES[rng.gen_range(NAMES.len())];
    let editable: Vec<&SymbolVersion> = snap
        .live_symbols()
        .map(|(_, sv)| sv)
        .filter(|sv| !IMPLS.contains(&sv.symbol_id.as_str()) && !taken.contains(&sv.symbol_id))
        .collect();
    let op = rng.gen_range(4);
    if op == 3 || editable.is_empty() {
        *fresh += 1;
        let id = format!("member_{fresh:03}");
        let rank = 100 + u64::try_from(*fresh).unwrap();
        return member(&id, name, parent, rank);
    }
    let mut sv = editable[rng.gen_range(editable.len())].clone();
    match op {
        0 => {
            let mut body = MockBody::decode(&sv.body);
            body.locals.insert(format!("edit_{fresh}"));
            *fresh += 1;
            sv.body = body.encode();
        }
        1 => sv.display_name = name.into(),
        _ => sv.parent_id = parent.map(Into::into),
    }
    sv.rehash();
    sv
}

fn ctx_of(seed: u64, phase: &str, round: usize) -> String {
    format!("seed {seed} {phase} round {round}")
}

/// Did a same-named member of a DIFFERENT parent sit next to `sv` in `snap`?
fn beside_other_parent(snap: &Snapshot, sv: &SymbolVersion) -> bool {
    snap.live_symbols().any(|(id, o)| {
        *id != sv.symbol_id
            && o.container_id == sv.container_id
            && o.namespace == sv.namespace
            && o.display_name == sv.display_name
            && o.parent_id != sv.parent_id
    })
}

fn assert_head_valid(store: &SqliteStore, adapter: &MockAdapter, ctx: &str) {
    if let Err(d) = adapter.assert_global_valid(&head(store)) {
        panic!("{ctx}: global oracle violated on HEAD: {d:?}");
    }
}

fn commit_round(
    seed: u64,
    round: usize,
    rng: &mut SplitMix64,
    store: &mut SqliteStore,
    fresh: &mut usize,
    cov: &mut Coverage,
) {
    let adapter = MockAdapter::sound();
    let ctx = ctx_of(seed, "commit", round);
    let base = head(store);
    let mut engine = CommitEngine::new(2);
    let mut staged = Vec::new();
    let mut taken = BTreeSet::new();
    for agent in ["A", "B"] {
        let sv = random_write(rng, &base, &taken, fresh);
        taken.insert(sv.symbol_id.clone());
        let tx = engine.begin_tx(store, agent, "main").unwrap();
        let touched = BTreeSet::from([CTR.to_string()]);
        engine
            .stage_write(&*store, &adapter, tx, sv.clone(), touched)
            .unwrap();
        staged.push((tx, sv));
    }
    if rng.gen_bool() {
        staged.reverse();
    }
    for (tx, sv) in staged {
        let t = tuple(&sv);
        let none = BTreeSet::new();
        let at_base = holder(&base, &t, &sv.symbol_id, &none);
        let now = head(store);
        let at_head = holder(&now, &t, &sv.symbol_id, &none);
        let outcome = engine.commit(store, &adapter, tx);
        match (&at_base, &at_head, &outcome) {
            (None, None, Ok(_)) => {
                if beside_other_parent(&now, &sv) {
                    cov.landed_beside_other_parent += 1;
                }
            }
            (None, None, Err(e)) => {
                panic!("{ctx}: false refusal of {} {t:?}: {e:?}", sv.symbol_id)
            }
            (Some(_), Some(_), Err(e)) => {
                assert!(
                    matches!(
                        e,
                        CommitError::ScopeCollision { .. } | CommitError::ValidationFailed(_)
                    ),
                    "{ctx}: {} must be refused as a scope collision, got {e:?}",
                    sv.symbol_id
                );
                assert!(
                    engine.active_tx(tx).is_some(),
                    "{ctx}: a refused tx stays open"
                );
                cov.refused_same_parent += 1;
                engine.abort(store, tx).unwrap();
            }
            (Some(h), Some(_), Ok(_)) => {
                panic!(
                    "{ctx}: {} landed on {t:?} already held by `{h}`",
                    sv.symbol_id
                )
            }
            (None, Some(_), Err(CommitError::ScopeCollision { .. })) => {
                cov.refused_at_phase2 += 1;
                engine.abort(store, tx).unwrap();
            }
            (_, _, result) => {
                cov.ambiguous += 1;
                if result.is_err() {
                    engine.abort(store, tx).unwrap();
                }
            }
        }
        assert_head_valid(store, &adapter, &ctx);
    }
}

fn merge_round(
    seed: u64,
    round: usize,
    rng: &mut SplitMix64,
    store: &mut SqliteStore,
    fresh: &mut usize,
    cov: &mut Coverage,
) {
    let adapter = MockAdapter::sound();
    let ctx = ctx_of(seed, "merge", round);
    let base = head(store);
    let main = store.get_ref("main").unwrap();
    let mut taken = BTreeSet::new();
    let mut heads = Vec::new();
    let mut writes = Vec::new();
    for (i, branch) in ["b1", "b2"].into_iter().enumerate() {
        let branch = format!("{branch}_{round}");
        store.cas_ref(&branch, None, main.clone()).unwrap();
        let mut engine = CommitEngine::new(1);
        let mut tip = main.clone();
        let sv = random_write(rng, &base, &taken, fresh);
        taken.insert(sv.symbol_id.clone());
        let tx = engine
            .begin_tx(store, format!("agent-{i}"), &branch)
            .unwrap();
        let touched = BTreeSet::from([CTR.to_string()]);
        engine
            .stage_write(&*store, &adapter, tx, sv.clone(), touched)
            .unwrap();
        match engine.commit(store, &adapter, tx) {
            Ok(commit) => {
                tip = commit.commit_id;
                writes.push(sv);
            }
            // Refused on its own branch: only because the base already held the tuple.
            Err(e) => {
                let held = holder(&base, &tuple(&sv), &sv.symbol_id, &BTreeSet::new());
                assert!(
                    held.is_some()
                        && matches!(
                            e,
                            CommitError::ScopeCollision { .. } | CommitError::ValidationFailed(_)
                        ),
                    "{ctx}: false branch refusal of {}: {e:?}",
                    sv.symbol_id
                );
                engine.abort(store, tx).unwrap();
            }
        }
        heads.push(tip);
    }
    // Oracle: the union of `base` and both branch writes, compared by raw tuple.
    let mut union = base.symbols.clone();
    for sv in &writes {
        union.insert(sv.symbol_id.clone(), sv.clone());
    }
    let union = Snapshot::from_maps(union, base.containers.clone());
    let dup = writes
        .iter()
        .any(|sv| holder(&union, &tuple(sv), &sv.symbol_id, &BTreeSet::new()).is_some());
    let outcome = MergeEngine::merge_commits(&*store, &adapter, &heads).unwrap();
    match (&outcome, dup) {
        (MergeOutcome::Merged(merged), false) => {
            if writes.iter().any(|sv| beside_other_parent(merged, sv)) {
                cov.merges_landed_beside_other_parent += 1;
            }
            MergeEngine::merge_into_ref(
                store,
                &adapter,
                &heads,
                "main",
                "merger",
                &PolicyContext::TrustedImport,
            )
            .unwrap()
            .unwrap_or_else(|c| panic!("{ctx}: merge_into_ref refused a clean merge: {c:?}"));
        }
        (MergeOutcome::Conflicts(_), true) => cov.merges_refused_same_parent += 1,
        (MergeOutcome::Merged(_), true) => {
            panic!("{ctx}: merged a same-parent duplicate: {writes:?}")
        }
        (MergeOutcome::Conflicts(c), false) => {
            panic!("{ctx}: false merge conflict on distinct parents: {c:?} for {writes:?}")
        }
    }
    assert_head_valid(store, &adapter, &ctx);
}

#[test]
fn scope_key_parent_dst_commits_and_merges() {
    let mut cov = Coverage::default();
    for seed in 0..SEEDS {
        let mut rng = SplitMix64::new(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ 0x0278);
        let mut store = SqliteStore::open_in_memory(0).unwrap();
        store.ensure_root(root(), "main").unwrap();
        let adapter = MockAdapter::sound();
        assert_head_valid(&store, &adapter, &format!("seed {seed} root"));
        let mut fresh = 0;
        for round in 0..COMMIT_ROUNDS {
            commit_round(seed, round, &mut rng, &mut store, &mut fresh, &mut cov);
        }
        for round in 0..MERGE_ROUNDS {
            merge_round(seed, round, &mut rng, &mut store, &mut fresh, &mut cov);
        }
    }
    assert!(cov.landed_beside_other_parent > 0, "{cov:?}");
    assert!(cov.refused_same_parent > 0, "{cov:?}");
    assert!(cov.refused_at_phase2 > 0, "{cov:?}");
    assert!(cov.merges_landed_beside_other_parent > 0, "{cov:?}");
    assert!(cov.merges_refused_same_parent > 0, "{cov:?}");
}
