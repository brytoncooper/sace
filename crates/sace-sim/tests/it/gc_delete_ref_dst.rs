//! DST for guarded `delete_ref` / `delete_branch` + `gc_sweep` (issue #27), matching
//! `models/gc.qnt` and `proofs/SACE/GC.lean`.
//!
//! Random seeds drive `create_branch` / `begin_tx` / commit / abort / the engine's guarded
//! [`CommitEngine::delete_ref`] (the same call `delete_branch` makes, issue #256) / `gc_sweep`
//! over many refs of one store. After EVERY step the four `refSafety` invariants of
//! the model hold (`noDanglingRef`, `noDanglingTxBase`, `openTxTargetRefExists`, `mainExists`),
//! and after every sweep a deleted branch's head is reclaimed exactly when nothing else (another
//! ref or an open tx pin) reaches it (`deletedHead_reclaimable` / `deletedHead_kept_if_live`).

use sace_engine::{CommitEngine, CommitError, MemoryStore, ObjectStore, StoreError, TxId};
use sace_model::{Container, Snapshot};
use sace_sim::{MockAdapter, MockBody, make_symbol};
use sace_store_sqlite::SqliteStore;
use std::collections::{BTreeMap, BTreeSet};

const MAIN: &str = "main";
const SYMS: u64 = 6;

fn root_snapshot() -> Snapshot {
    let mut syms = BTreeMap::new();
    let mut ctrs = BTreeMap::new();
    ctrs.insert(
        "m0".to_string(),
        Container::new("m0", "mock", "module", "m0.mock", false),
    );
    for i in 0..SYMS {
        let id = format!("s{i}");
        syms.insert(
            id.clone(),
            make_symbol(
                &id,
                &id,
                "val",
                "m0",
                "1.0",
                &MockBody::default(),
                i + 1,
                None,
            ),
        );
    }
    Snapshot::from_maps(syms, ctrs)
}

fn head_snapshot(store: &dyn ObjectStore, r: &str) -> String {
    let cid = store.get_ref(r).unwrap();
    store.get_commit(&cid).unwrap().snapshot_id
}

/// Run `seeds` random walks on stores built by `open`. `exact_reclaim` additionally asserts that
/// a deleted, unreferenced, unpinned head IS reclaimed (true for `MemoryStore`, whose roots are
/// exactly refs ∪ pins; `SqliteStore` also keeps delta parents of live roots, so it only gets the
/// one-directional "live roots survive" check). Returns how many deleted heads were reclaimed.
fn run_walks<S: ObjectStore>(
    label: &str,
    seeds: u64,
    exact_reclaim: bool,
    mut open: impl FnMut(u64) -> S,
) -> usize {
    let adapter = MockAdapter::sound();
    let mut reclaimed_deleted_heads = 0usize;
    for seed in 1..=seeds {
        let mut store = open(seed);
        let mut engine = CommitEngine::new(1);
        let mut rng = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        let mut pick = |n: usize| -> usize {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            usize::try_from(rng % u64::try_from(n).unwrap()).unwrap()
        };
        let mut open_txs: BTreeMap<TxId, (String, String)> = BTreeMap::new();
        let mut deleted_heads: BTreeSet<String> = BTreeSet::new();
        let mut forked = 0usize;
        for step in 0..80usize {
            let ctx = format!("{label} seed {seed} step {step}");
            let refs: Vec<String> = store.list_refs().into_keys().collect();
            let mut swept = false;
            match pick(12) {
                0 | 1 if refs.len() < 6 => {
                    let from = store.get_ref(&refs[pick(refs.len())]).unwrap();
                    forked += 1;
                    store.cas_ref(&format!("b{forked}"), None, from).unwrap();
                }
                2 | 3 if open_txs.len() < 3 => {
                    let target = refs[pick(refs.len())].clone();
                    let tx = engine.begin_tx(&mut store, "dst", target.as_str()).unwrap();
                    let base = engine.active_tx(tx).unwrap().base_snapshot_id.clone();
                    open_txs.insert(tx, (target, base));
                }
                4 if !open_txs.is_empty() => {
                    let tx = *open_txs.keys().nth(pick(open_txs.len())).unwrap();
                    engine.abort(&mut store, tx).unwrap();
                    open_txs.remove(&tx);
                }
                5..=7 => {
                    let victim = refs[pick(refs.len())].clone();
                    let has_open = open_txs.values().any(|(t, _)| *t == victim);
                    let snapshot = head_snapshot(&store, &victim);
                    match engine.delete_ref(&mut store, &victim) {
                        Ok(head) => {
                            assert!(victim != MAIN && !has_open, "{ctx}: guard let {victim} go");
                            assert_eq!(store.get_commit(&head).unwrap().snapshot_id, snapshot);
                            assert!(
                                matches!(store.get_ref(&victim), Err(StoreError::RefNotFound(_))),
                                "{ctx}: {victim} still exists"
                            );
                            deleted_heads.insert(snapshot);
                        }
                        Err(CommitError::ProtectedRef(name)) => {
                            assert_eq!(name, MAIN, "{ctx}: spurious protected refusal");
                        }
                        Err(CommitError::RefInUse { ref_name, tx_ids }) => {
                            assert!(
                                has_open && ref_name == victim,
                                "{ctx}: spurious in-use refusal"
                            );
                            assert!(
                                tx_ids
                                    .iter()
                                    .all(|tx| open_txs.get(tx).is_some_and(|(t, _)| *t == victim)),
                                "{ctx}: {tx_ids:?}"
                            );
                        }
                        Err(e) => panic!("{ctx}: unexpected delete_ref error {e}"),
                    }
                }
                8 | 9 => {
                    store.gc_sweep();
                    swept = true;
                }
                _ => {
                    // A one-shot commit on a random ref (advances that ref's head).
                    let target = refs[pick(refs.len())].clone();
                    let tx = engine.begin_tx(&mut store, "dst", target.as_str()).unwrap();
                    let base = engine.active_tx(tx).unwrap().base_snapshot_id.clone();
                    let victim = format!("s{}", pick(usize::try_from(SYMS).unwrap()));
                    let mut sv = store.get_snapshot(&base).unwrap().symbols[&victim].clone();
                    sv.body = format!("body_{seed}_{step}_{target}");
                    engine
                        .stage_write(&store, &adapter, tx, sv, BTreeSet::new())
                        .unwrap();
                    engine.commit(&mut store, &adapter, tx).unwrap();
                }
            }

            // ── refSafety (gc.qnt) / Inv (GC.lean) after every step ──
            let refs = store.list_refs();
            assert!(refs.contains_key(MAIN), "{ctx}: mainExists");
            let mut roots: BTreeSet<String> = BTreeSet::new();
            for r in refs.keys() {
                let snap = head_snapshot(&store, r);
                assert!(store.has_snapshot(&snap), "{ctx}: noDanglingRef {r}");
                roots.insert(snap);
            }
            for (tx, (target, base)) in &open_txs {
                assert!(
                    refs.contains_key(target),
                    "{ctx}: openTxTargetRefExists tx {tx} -> {target}"
                );
                assert_eq!(
                    &engine.active_tx(*tx).unwrap().base_snapshot_id,
                    base,
                    "{ctx}"
                );
                assert!(store.has_snapshot(base), "{ctx}: noDanglingTxBase tx {tx}");
                roots.insert(base.clone());
            }

            // ── conditional reclaimability right after a sweep ──
            if swept {
                for snap in &deleted_heads {
                    if roots.contains(snap) {
                        assert!(
                            store.has_snapshot(snap),
                            "{ctx}: live deleted head {snap} lost"
                        );
                    } else if exact_reclaim {
                        assert!(
                            !store.has_snapshot(snap),
                            "{ctx}: unreachable deleted head {snap} survived gc_sweep"
                        );
                    }
                }
                let before = deleted_heads.len();
                deleted_heads.retain(|s| store.has_snapshot(s));
                reclaimed_deleted_heads += before - deleted_heads.len();
            }
        }
    }
    reclaimed_deleted_heads
}

#[test]
fn dst_guarded_delete_ref_and_gc_sweep_memory_store() {
    let reclaimed = run_walks("memory", 60, true, |_| {
        MemoryStore::init_with_root(root_snapshot(), MAIN).0
    });
    assert!(reclaimed > 0, "no deleted branch head was ever reclaimed");
}

#[test]
fn dst_guarded_delete_ref_and_gc_sweep_sqlite_store() {
    let dir =
        std::env::temp_dir().join(format!("sace-dst-gc-delete-ref-{}", crate::unique_suffix()));
    std::fs::create_dir_all(&dir).unwrap();
    let reclaimed = run_walks("sqlite", 20, false, |seed| {
        let mut store = SqliteStore::open(dir.join(format!("{seed}.db")), 4).unwrap();
        store.ensure_root(root_snapshot(), MAIN).unwrap();
        store
    });
    let _ = std::fs::remove_dir_all(&dir);
    assert!(reclaimed > 0, "no deleted branch head was ever reclaimed");
}

/// Counterpart of `bugDeleteRefWithOpenTx` / `unguardedDelete_breaks_openTxTargetRefExists`:
/// the guard refuses a ref with an open tx, and skipping it leaves the tx targeting a missing
/// ref while its pinned base still survives `gc_sweep` — so only `openTxTargetRefExists`, not
/// `noDanglingTxBase`, detects the bug. Also `delete_main` is refused (`bugDeleteMain`).
#[test]
fn delete_ref_guards_are_load_bearing() {
    let (mut store, _) = MemoryStore::init_with_root(root_snapshot(), MAIN);
    let mut engine = CommitEngine::new(1);
    let main_head = store.get_ref(MAIN).unwrap();
    store.cas_ref("feat", None, main_head).unwrap();

    let e = engine.delete_ref(&mut store, MAIN).unwrap_err();
    assert_eq!(e, CommitError::ProtectedRef(MAIN.into()));
    assert!(e.to_string().contains("protected ref `main`"), "{e}");
    assert!(store.get_ref(MAIN).is_ok());

    let tx = engine.begin_tx(&mut store, "a", "feat").unwrap();
    let base = engine.active_tx(tx).unwrap().base_snapshot_id.clone();
    let e = engine.delete_ref(&mut store, "feat").unwrap_err();
    assert_eq!(
        e,
        CommitError::RefInUse {
            ref_name: "feat".into(),
            tx_ids: vec![tx],
        }
    );
    assert!(
        e.to_string().contains("open transaction") && e.to_string().contains(&tx.to_string()),
        "{e}"
    );
    assert!(matches!(
        engine.delete_ref(&mut store, "missing"),
        Err(CommitError::Store(StoreError::RefNotFound(_)))
    ));
    assert!(
        store.get_ref("feat").is_ok(),
        "refused delete must keep the ref"
    );

    // Planted bug: bypass the guard.
    store.delete_ref("feat").unwrap();
    store.delete_ref(MAIN).unwrap();
    store.gc_sweep();
    assert!(
        store.has_snapshot(&base),
        "pin keeps the base alive (noDanglingTxBase holds)"
    );
    let target = &engine.active_tx(tx).unwrap().target_ref;
    assert!(
        matches!(store.get_ref(target), Err(StoreError::RefNotFound(_))),
        "openTxTargetRefExists is what the unguarded delete violates"
    );
    assert!(
        store.get_ref(MAIN).is_err(),
        "mainExists is what deleting main violates"
    );

    // With the guard: abort, then the delete goes through and the head becomes reclaimable.
    engine.abort(&mut store, tx).unwrap();
    store.gc_sweep();
    assert!(
        !store.has_snapshot(&base),
        "unreferenced, unpinned head is reclaimed"
    );
}
