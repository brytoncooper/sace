//! Issue #26: merge DAG hardening, driven through the real `CommitEngine` + `MergeEngine`.
//!
//! Mirrors `models/merge.qnt` (`seqMonotonic`, `boundedAncestryExact`, `dagHardeningRules`) and
//! `proofs/SACE/Merge.lean` §`DagHardening`:
//! - every commit's `seq` is strictly above each parent's (the store-enforced generation);
//! - the `seq`-bounded `CommitGraph` walks agree with the full `ancestors()` oracle, and the
//!   merge bases are the maximal common ancestors;
//! - `parents[0]` of every merge commit is the target's pre-merge HEAD;
//! - `classify_fast_forward` follows the first-parent rule;
//! - a criss-cross merge, a second-parent history, and a revert-then-remerge behave as specified.

use sace_engine::{
    CommitEngine, CommitGraph, FastForward, MemoryStore, MergeConflict, MergeEngine, MergeOutcome,
    ObjectStore, check_commit_seq, classify_fast_forward,
};
use sace_model::{Commit, Container, Snapshot, SymbolVersion};
use sace_sim::{MockAdapter, MockBody, make_symbol};
use std::collections::{BTreeMap, BTreeSet};

const SYMS: [&str; 6] = ["s0", "s1", "s2", "s3", "s4", "s5"];
const BRANCHES: [&str; 4] = ["main", "b1", "b2", "b3"];

/// One container `m1` holding `s0..s5` (no cross-symbol calls), with every branch at the root.
fn repo() -> (MemoryStore, Snapshot) {
    let mut ctr = Container::new("m1", "mock", "module", "m1.mock", true);
    let mut syms = BTreeMap::new();
    for (rank, sid) in (1u64..).zip(SYMS) {
        let sv = make_symbol(
            sid,
            sid,
            "val",
            "m1",
            "1.0",
            &MockBody::default(),
            rank,
            None,
        );
        syms.insert(sid.to_string(), sv);
        ctr.members.push(sid.to_string());
    }
    ctr.rehash();
    let root = Snapshot::from_maps(syms, BTreeMap::from([("m1".to_string(), ctr)]));
    let (mut store, root_id) = MemoryStore::init_with_root(root.clone(), "main");
    for b in &BRANCHES[1..] {
        store.cas_ref(b, None, root_id.clone()).unwrap();
    }
    (store, root)
}

/// Commit `bodies` (`symbol_id -> body`) on `branch` as one engine tx; the new commit.
fn commit_bodies(
    store: &mut MemoryStore,
    adapter: &MockAdapter,
    branch: &str,
    bodies: &[(&str, String)],
) -> Commit {
    let mut engine = CommitEngine::new(1);
    let tx = engine.begin_tx(store, "dst", branch).unwrap();
    let base = engine.active_tx(tx).unwrap().base_snapshot_id.clone();
    let snap = store.get_snapshot(&base).unwrap();
    for (sid, body) in bodies {
        let mut sv: SymbolVersion = snap.symbols[*sid].clone();
        sv.body.clone_from(body);
        engine
            .stage_write(store, adapter, tx, sv, BTreeSet::new())
            .unwrap();
    }
    engine.commit(store, adapter, tx).unwrap()
}

/// `sid`'s body on `branch` with one more local `tag` (a fresh, valid body edit).
fn edited_body(store: &MemoryStore, branch: &str, sid: &str, tag: &str) -> String {
    let (_, snap) = store.head_snapshot(branch).unwrap();
    let mut body = MockBody::decode(&snap.symbols[sid].body);
    body.locals.insert(tag.to_string());
    body.encode()
}

/// Every commit reachable from any ref.
fn all_commits(store: &MemoryStore) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for head in store.list_refs().into_values() {
        out.extend(store.ancestors(&head).unwrap());
    }
    out
}

/// Oracle: first-parent chain of `head` by walking `parents[0]`.
fn fp_chain(store: &MemoryStore, head: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::from([head.to_string()]);
    let mut cur = store.get_commit(head).unwrap();
    while let Some(p) = cur.parents.first().cloned() {
        out.insert(p.clone());
        cur = store.get_commit(&p).unwrap();
    }
    out
}

/// Oracle: maximal common ancestors of `commits` from the full ancestor sets.
fn oracle_bases(store: &MemoryStore, commits: &BTreeSet<String>) -> BTreeSet<String> {
    let anc: BTreeMap<&String, BTreeSet<String>> = commits
        .iter()
        .map(|c| (c, store.ancestors(c).unwrap()))
        .collect();
    let common: BTreeSet<String> = anc
        .values()
        .fold(None, |acc: Option<BTreeSet<String>>, a| {
            Some(acc.map_or_else(|| a.clone(), |acc| &acc & a))
        })
        .unwrap_or_default();
    common
        .iter()
        .filter(|c| {
            !common
                .iter()
                .any(|o| o != *c && store.ancestors(o).unwrap().contains(*c))
        })
        .cloned()
        .collect()
}

/// Oracle for [`classify_fast_forward`].
fn oracle_ff(store: &MemoryStore, target: &str, commit: &str) -> FastForward {
    if store.ancestors(target).unwrap().contains(commit) {
        FastForward::UpToDate
    } else if fp_chain(store, commit).contains(target) {
        FastForward::FirstParent
    } else if store.ancestors(commit).unwrap().contains(target) {
        FastForward::NotFirstParent
    } else {
        FastForward::Diverged
    }
}

/// Global DAG invariants over `pairs` of commits (plus `seq` on every commit).
fn check_dag(store: &MemoryStore, pairs: &[(String, String)], ctx: &str) {
    for c in all_commits(store) {
        let commit = store.get_commit(&c).unwrap();
        for p in &commit.parents {
            let ps = store.get_commit(p).unwrap().seq;
            assert!(
                ps < commit.seq,
                "{ctx}: seq {} <= parent seq {ps}",
                commit.seq
            );
        }
        check_commit_seq(store, &commit).unwrap();
    }
    let mut graph = CommitGraph::new(store);
    for (a, b) in pairs {
        let full = store.ancestors(b).unwrap().contains(a);
        assert_eq!(graph.is_ancestor(a, b), full, "{ctx}: {a} in anc({b})");
        let fp = fp_chain(store, b).contains(a);
        assert_eq!(
            graph.on_first_parent_chain(b, a),
            fp,
            "{ctx}: {a} on fp({b})"
        );
        assert_eq!(
            classify_fast_forward(store, a, b),
            oracle_ff(store, a, b),
            "{ctx}: ff({a} <- {b})"
        );
        if a != b {
            let pair = BTreeSet::from([a.clone(), b.clone()]);
            assert_eq!(
                graph.merge_bases(&pair).unwrap(),
                oracle_bases(store, &pair),
                "{ctx}: bases({a}, {b})"
            );
        }
    }
    assert!(graph.is_monotonic(), "{ctx}");
}

/// xorshift64 picker.
struct Rng(u64);

impl Rng {
    fn pick(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        usize::try_from(self.0 % u64::try_from(n).unwrap()).unwrap()
    }
}

/// Merge `source`'s HEAD into `target` and check the merge-commit and fail-closed rules.
fn merge_step(store: &mut MemoryStore, adapter: &MockAdapter, target: &str, source: &str) {
    let before = store.get_ref(target).unwrap();
    let src = store.get_ref(source).unwrap();
    let result = MergeEngine::merge_into_ref(
        store,
        adapter,
        std::slice::from_ref(&src),
        target,
        "dst",
        &sace_engine::PolicyContext::TrustedImport,
    )
    .unwrap();
    match result {
        Ok(merge) => {
            assert_eq!(merge.parents[0], before, "parents[0] is the target HEAD");
            let parents: BTreeSet<&String> = merge.parents.iter().collect();
            assert_eq!(parents, BTreeSet::from([&before, &src]));
            assert_eq!(parents.len(), merge.parents.len(), "no duplicate parents");
            assert_eq!(store.get_ref(target).unwrap(), merge.commit_id);
        }
        Err(conflicts) => {
            assert_eq!(
                store.get_ref(target).unwrap(),
                before,
                "conflicts never move"
            );
            for c in &conflicts {
                if let MergeConflict::PreviouslyUndoneMerge {
                    merged_commit,
                    undoing_commit,
                    ..
                } = c
                {
                    assert!(store.ancestors(&before).unwrap().contains(merged_commit));
                    assert!(!fp_chain(store, &before).contains(merged_commit));
                    assert!(!store.ancestors(&src).unwrap().contains(undoing_commit));
                }
            }
        }
    }
}

/// One random step: an edit, a revert of a symbol to its root body, or a branch merge.
fn random_step(
    store: &mut MemoryStore,
    adapter: &MockAdapter,
    root: &Snapshot,
    rng: &mut Rng,
    step: usize,
) {
    let branch = BRANCHES[rng.pick(BRANCHES.len())];
    let sid = SYMS[rng.pick(SYMS.len() - 1)];
    match rng.pick(8) {
        0..=2 => {
            let body = edited_body(store, branch, sid, &format!("v{step}"));
            commit_bodies(store, adapter, branch, &[(sid, body)]);
        }
        3 => {
            // The revert also bumps `s5` so its snapshot never equals an older one.
            let bump = edited_body(store, branch, "s5", &format!("r{step}"));
            let original = root.symbols[sid].body.clone();
            commit_bodies(store, adapter, branch, &[(sid, original), ("s5", bump)]);
        }
        _ => {
            let source = BRANCHES[rng.pick(BRANCHES.len())];
            if source != branch {
                merge_step(store, adapter, branch, source);
            }
        }
    }
}

/// DST: random edit / revert / merge schedules over 4 branches; DAG invariants hold after
/// every step (heads) and over every pair of commits at the end of each seed.
#[test]
fn dst_merge_dag_hardening_invariants() {
    let adapter = MockAdapter::sound();
    for seed in 1..=24u64 {
        let (mut store, root) = repo();
        let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        for step in 0..40usize {
            random_step(&mut store, &adapter, &root, &mut rng, step);
            let heads: Vec<String> = store.list_refs().into_values().collect();
            let pairs: Vec<(String, String)> = heads
                .iter()
                .flat_map(|a| heads.iter().map(move |b| (a.clone(), b.clone())))
                .collect();
            check_dag(&store, &pairs, &format!("seed {seed} step {step}"));
        }
        let commits: Vec<String> = all_commits(&store).into_iter().collect();
        let pairs: Vec<(String, String)> = commits
            .iter()
            .flat_map(|a| commits.iter().map(move |b| (a.clone(), b.clone())))
            .collect();
        check_dag(&store, &pairs, &format!("seed {seed} final"));
        // Commutativity of the merged snapshot over the final heads (any order).
        let heads: Vec<String> = store.list_refs().into_values().collect();
        let mut reversed = heads.clone();
        reversed.reverse();
        assert_eq!(
            MergeEngine::merge_commits(&store, &adapter, &heads).unwrap(),
            MergeEngine::merge_commits(&store, &adapter, &reversed).unwrap(),
            "seed {seed}: merge order independence"
        );
    }
}

/// Criss-cross: `b1` and `b2` merge each other; re-merging them finds BOTH earlier heads as
/// merge bases (no lowest-id tie-break) and lands with the target first.
#[test]
fn criss_cross_merge_has_two_bases_and_target_first_parent() {
    let adapter = MockAdapter::sound();
    let (mut store, _) = repo();
    let body = edited_body(&store, "b1", "s1", "a");
    let a = commit_bodies(&mut store, &adapter, "b1", &[("s1", body)]);
    let body = edited_body(&store, "b2", "s2", "b");
    let b = commit_bodies(&mut store, &adapter, "b2", &[("s2", body)]);
    let x = MergeEngine::merge_into_ref(
        &mut store,
        &adapter,
        std::slice::from_ref(&b.commit_id),
        "b1",
        "x",
        &sace_engine::PolicyContext::TrustedImport,
    )
    .unwrap()
    .unwrap();
    let y = MergeEngine::merge_into_ref(
        &mut store,
        &adapter,
        std::slice::from_ref(&a.commit_id),
        "b2",
        "y",
        &sace_engine::PolicyContext::TrustedImport,
    )
    .unwrap()
    .unwrap();
    assert_eq!(x.parents, vec![a.commit_id.clone(), b.commit_id.clone()]);
    assert_eq!(y.parents, vec![b.commit_id.clone(), a.commit_id.clone()]);
    let bases = CommitGraph::new(&store)
        .merge_bases(&BTreeSet::from([x.commit_id.clone(), y.commit_id.clone()]))
        .unwrap();
    assert_eq!(
        bases,
        BTreeSet::from([a.commit_id.clone(), b.commit_id.clone()])
    );
    let body = edited_body(&store, "b1", "s3", "x2");
    let x2 = commit_bodies(&mut store, &adapter, "b1", &[("s3", body)]);
    let merged = MergeEngine::merge_into_ref(
        &mut store,
        &adapter,
        std::slice::from_ref(&y.commit_id),
        "b1",
        "m",
        &sace_engine::PolicyContext::TrustedImport,
    )
    .unwrap()
    .unwrap();
    assert_eq!(merged.parents, vec![x2.commit_id, y.commit_id]);
    let (_, head) = store.head_snapshot("b1").unwrap();
    for (sid, tag) in [("s1", "a"), ("s2", "b"), ("s3", "x2")] {
        assert!(
            MockBody::decode(&head.symbols[sid].body)
                .locals
                .contains(tag)
        );
    }
}

/// Second parent: `b1` merges `main` in through its SECOND parent, so moving `main` to it
/// would rewrite `main`'s first-parent history; a plain descendant of `main` may fast-forward.
#[test]
fn second_parent_descendant_is_not_a_first_parent_fast_forward() {
    let adapter = MockAdapter::sound();
    let (mut store, _) = repo();
    let body = edited_body(&store, "main", "s1", "m");
    let m = commit_bodies(&mut store, &adapter, "main", &[("s1", body)]);
    let body = edited_body(&store, "b1", "s2", "f");
    commit_bodies(&mut store, &adapter, "b1", &[("s2", body)]);
    let side = MergeEngine::merge_into_ref(
        &mut store,
        &adapter,
        std::slice::from_ref(&m.commit_id),
        "b1",
        "s",
        &sace_engine::PolicyContext::TrustedImport,
    )
    .unwrap()
    .unwrap();
    assert_eq!(side.parents[1], m.commit_id);
    assert_eq!(
        classify_fast_forward(&store, &m.commit_id, &side.commit_id),
        FastForward::NotFirstParent
    );
    let b2 = store.get_ref("b2").unwrap();
    store.cas_ref("b2", Some(&b2), m.commit_id.clone()).unwrap();
    let body = edited_body(&store, "b2", "s3", "l");
    let linear = commit_bodies(&mut store, &adapter, "b2", &[("s3", body)]);
    assert_eq!(
        classify_fast_forward(&store, &m.commit_id, &linear.commit_id),
        FastForward::FirstParent
    );
    assert_eq!(
        classify_fast_forward(&store, &linear.commit_id, &m.commit_id),
        FastForward::UpToDate
    );
    assert_eq!(
        classify_fast_forward(&store, &linear.commit_id, &side.commit_id),
        FastForward::Diverged
    );
}

/// Revert-then-remerge: `main` merges `b1`, reverts its change, and `b1` keeps going. The
/// re-merge reports `PreviouslyUndoneMerge` (never silently keeps the revert); a resolution
/// re-applies the change explicitly.
#[test]
fn revert_then_remerge_reports_previously_undone_merge() {
    let adapter = MockAdapter::sound();
    let (mut store, root) = repo();
    let feature_body = edited_body(&store, "b1", "s1", "feature");
    let f1 = commit_bodies(&mut store, &adapter, "b1", &[("s1", feature_body.clone())]);
    let m1 = MergeEngine::merge_into_ref(
        &mut store,
        &adapter,
        std::slice::from_ref(&f1.commit_id),
        "main",
        "m",
        &sace_engine::PolicyContext::TrustedImport,
    )
    .unwrap()
    .unwrap();
    assert_eq!(m1.parents[1], f1.commit_id);
    let bump = edited_body(&store, "main", "s5", "revert");
    let revert = commit_bodies(
        &mut store,
        &adapter,
        "main",
        &[("s1", root.symbols["s1"].body.clone()), ("s5", bump)],
    );
    let body = edited_body(&store, "b1", "s2", "more");
    let f2 = commit_bodies(&mut store, &adapter, "b1", &[("s2", body)]);

    let conflicts = MergeEngine::merge_into_ref(
        &mut store,
        &adapter,
        std::slice::from_ref(&f2.commit_id),
        "main",
        "m",
        &sace_engine::PolicyContext::TrustedImport,
    )
    .unwrap()
    .unwrap_err();
    assert_eq!(
        conflicts,
        vec![MergeConflict::PreviouslyUndoneMerge {
            symbol_id: "s1".into(),
            merged_commit: f1.commit_id.clone(),
            undoing_commit: revert.commit_id.clone(),
        }]
    );
    assert_eq!(store.get_ref("main").unwrap(), revert.commit_id);
    // Commutativity is unaffected: the pure merge still keeps the causally dominant revert.
    let pure = MergeEngine::merge_commits(
        &store,
        &adapter,
        &[f2.commit_id.clone(), revert.commit_id.clone()],
    )
    .unwrap();
    let MergeOutcome::Merged(pure) = pure else {
        panic!("{pure:?}")
    };
    assert_eq!(pure.symbols["s1"].body, root.symbols["s1"].body);

    let resolved = MergeEngine::merge_into_ref_with_resolutions(
        &mut store,
        &adapter,
        &[f2.commit_id],
        "main",
        "m",
        &BTreeMap::from([("s1".to_string(), feature_body.clone())]),
        &sace_engine::PolicyContext::TrustedImport,
    )
    .unwrap()
    .unwrap();
    assert_eq!(resolved.parents[0], revert.commit_id);
    let (_, head) = store.head_snapshot("main").unwrap();
    assert_eq!(head.symbols["s1"].body, feature_body);
    assert!(
        MockBody::decode(&head.symbols["s2"].body)
            .locals
            .contains("more")
    );
}

/// Issue #257: revert of a MULTI-commit branch. `b1` edits `s1` in two commits, `main` merges
/// it and reverts `s1` to its pre-merge body; the re-merge must report the undone merge (the
/// pre-merge TARGET body, not the last branch commit's first parent, is what the revert
/// restored), and a resolution re-applies the branch body.
#[test]
fn multi_commit_revert_then_remerge_reports_previously_undone_merge() {
    let adapter = MockAdapter::sound();
    let (mut store, root) = repo();
    let first = edited_body(&store, "b1", "s1", "first");
    commit_bodies(&mut store, &adapter, "b1", &[("s1", first)]);
    let second = edited_body(&store, "b1", "s1", "second");
    let f2 = commit_bodies(&mut store, &adapter, "b1", &[("s1", second.clone())]);
    MergeEngine::merge_into_ref(
        &mut store,
        &adapter,
        std::slice::from_ref(&f2.commit_id),
        "main",
        "m",
        &sace_engine::PolicyContext::TrustedImport,
    )
    .unwrap()
    .unwrap();
    let bump = edited_body(&store, "main", "s5", "revert");
    let revert = commit_bodies(
        &mut store,
        &adapter,
        "main",
        &[("s1", root.symbols["s1"].body.clone()), ("s5", bump)],
    );
    let more = edited_body(&store, "b1", "s2", "more");
    let f3 = commit_bodies(&mut store, &adapter, "b1", &[("s2", more)]);

    let conflicts = MergeEngine::merge_into_ref(
        &mut store,
        &adapter,
        std::slice::from_ref(&f3.commit_id),
        "main",
        "m",
        &sace_engine::PolicyContext::TrustedImport,
    )
    .unwrap()
    .unwrap_err();
    assert_eq!(
        conflicts,
        vec![MergeConflict::PreviouslyUndoneMerge {
            symbol_id: "s1".into(),
            merged_commit: f2.commit_id.clone(),
            undoing_commit: revert.commit_id.clone(),
        }]
    );
    assert_eq!(store.get_ref("main").unwrap(), revert.commit_id);

    let resolved = MergeEngine::merge_into_ref_with_resolutions(
        &mut store,
        &adapter,
        &[f3.commit_id],
        "main",
        "m",
        &BTreeMap::from([("s1".to_string(), second.clone())]),
        &sace_engine::PolicyContext::TrustedImport,
    )
    .unwrap()
    .unwrap();
    assert_eq!(resolved.parents[0], revert.commit_id);
    let (_, head) = store.head_snapshot("main").unwrap();
    assert_eq!(head.symbols["s1"].body, second);
    assert!(
        MockBody::decode(&head.symbols["s2"].body)
            .locals
            .contains("more")
    );
}

/// Issue #257: a symbol a branch CREATED, merged, then deleted on the target. The re-merge
/// reports it as undone, and a resolution re-creates it (alive, with container membership)
/// instead of failing unresolvably.
#[test]
fn target_deleted_symbol_is_resurrected_by_a_resolution() {
    let adapter = MockAdapter::sound();
    let (mut store, _) = repo();
    let mut engine = CommitEngine::new(1);
    let tx = engine.begin_tx(&mut store, "dst", "b1").unwrap();
    let created = make_symbol("n", "n", "val", "m1", "1.0", &MockBody::default(), 7, None);
    engine
        .stage_write(&store, &adapter, tx, created, BTreeSet::new())
        .unwrap();
    let feat = engine.commit(&mut store, &adapter, tx).unwrap();
    MergeEngine::merge_into_ref(
        &mut store,
        &adapter,
        std::slice::from_ref(&feat.commit_id),
        "main",
        "m",
        &sace_engine::PolicyContext::TrustedImport,
    )
    .unwrap()
    .unwrap();

    let tx = engine.begin_tx(&mut store, "dst", "main").unwrap();
    let base = engine.active_tx(tx).unwrap().base_snapshot_id.clone();
    let n = store.get_snapshot(&base).unwrap().symbols["n"].clone();
    let branch_body = n.body.clone();
    engine
        .stage_write(&store, &adapter, tx, n.deleted(), BTreeSet::new())
        .unwrap();
    let delete = engine.commit(&mut store, &adapter, tx).unwrap();
    let (_, head) = store.head_snapshot("main").unwrap();
    assert!(!head.symbols.get("n").is_some_and(|sv| sv.alive));
    let more = edited_body(&store, "b1", "s2", "more");
    let f2 = commit_bodies(&mut store, &adapter, "b1", &[("s2", more)]);

    let conflicts = MergeEngine::merge_into_ref(
        &mut store,
        &adapter,
        std::slice::from_ref(&f2.commit_id),
        "main",
        "m",
        &sace_engine::PolicyContext::TrustedImport,
    )
    .unwrap()
    .unwrap_err();
    assert_eq!(
        conflicts,
        vec![MergeConflict::PreviouslyUndoneMerge {
            symbol_id: "n".into(),
            merged_commit: feat.commit_id.clone(),
            undoing_commit: delete.commit_id.clone(),
        }]
    );

    let resolved = MergeEngine::merge_into_ref_with_resolutions(
        &mut store,
        &adapter,
        &[f2.commit_id],
        "main",
        "m",
        &BTreeMap::from([("n".to_string(), branch_body.clone())]),
        &sace_engine::PolicyContext::TrustedImport,
    )
    .unwrap()
    .unwrap();
    assert_eq!(resolved.parents[0], delete.commit_id);
    let (_, head) = store.head_snapshot("main").unwrap();
    assert!(head.symbols["n"].alive);
    assert_eq!(head.symbols["n"].body, branch_body);
    assert!(head.containers["m1"].members.contains(&"n".to_string()));
}
