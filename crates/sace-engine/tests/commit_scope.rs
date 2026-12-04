//! Regression tests for Phase 1 scope uniqueness.

use sace_engine::{CommitEngine, CommitError, RouterAdapter};
use sace_model::{Container, Contract, Diagnostic, Snapshot, SymbolVersion};
use std::collections::{BTreeMap, BTreeSet};

#[test]
#[allow(
    clippy::panic,
    reason = "an unexpected validation result fails the test"
)]
fn phase1_reports_all_live_scope_collisions_in_symbol_order() {
    let mut symbols = BTreeMap::new();
    for (order_rank, (id, name, namespace, container, alive)) in (1u64..).zip([
        ("a_live", "target", "val", "edited", true),
        ("b_write", "before_b", "val", "edited", true),
        ("c_deleted", "target", "val", "edited", false),
        ("d_write", "before_d", "val", "edited", true),
        ("e_other_namespace", "target", "type", "edited", true),
        ("f_other_container", "target", "val", "other", true),
        ("z_live", "target", "val", "edited", true),
    ]) {
        let mut symbol = SymbolVersion {
            symbol_id: id.into(),
            alive,
            language: "test".into(),
            kind: if id == "z_live" { "const" } else { "function" }.into(),
            display_name: name.into(),
            namespace: namespace.into(),
            container_id: container.into(),
            parent_id: None,
            visibility: "pub".into(),
            body: String::new(),
            doc: String::new(),
            contract: Contract::new("test", ""),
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
        symbol.rehash();
        symbols.insert(id.to_string(), symbol);
    }
    let containers = ["edited", "other"]
        .into_iter()
        .map(|id| {
            let path = format!("{id}.test");
            let mut container = Container::new(id, "test", "module", path, false);
            container.members = symbols
                .values()
                .filter(|symbol| symbol.alive && symbol.container_id == id)
                .map(|symbol| symbol.symbol_id.clone())
                .collect();
            container.rehash();
            (id.to_string(), container)
        })
        .collect();

    let snapshot = Snapshot::from_maps(symbols, containers);
    let writes = ["b_write", "d_write"]
        .into_iter()
        .map(|id| (id.to_string(), snapshot.symbols[id].renamed("target")))
        .collect();
    let adapter = RouterAdapter::new();
    let result = CommitEngine::phase1_check(&adapter, &snapshot, &writes, &BTreeSet::new());
    let Err(CommitError::ValidationFailed(diagnostics)) = result else {
        panic!("expected scope collision diagnostics");
    };
    let expected = [
        ("b_write", "a_live"),
        ("b_write", "d_write"),
        ("b_write", "z_live"),
        ("d_write", "a_live"),
        ("d_write", "b_write"),
        ("d_write", "z_live"),
    ]
    .map(|(id, peer)| Diagnostic {
        symbol_id: id.to_string(),
        line: 1,
        message: format!("scope collision on (edited, val, target) with `{peer}`"),
        suggestion: Some("rename one of the symbols or change namespace".into()),
    });
    assert_eq!(diagnostics, expected);
}

// ── Issue #278: the scope key includes the structural parent ────────────────────────────────
//
// `axum/src/util.rs` holds `impl PercentDecodedStr { pub fn new(..) }` and
// `impl MapIntoResponse { pub fn new(..) }`: both methods live in one container and namespace
// under the same display name, but under distinct parents. Before #278 the scope key omitted
// `parent_id`, so editing either `new` failed with a false scope collision.

mod parent_scope {
    #![allow(
        clippy::expect_used,
        clippy::panic,
        reason = "integration-test helpers: a failed setup step IS a test failure"
    )]

    use sace_engine::{
        CommitEngine, CommitError, CompatClass, LanguageAdapter, MemoryStore, ObjectStore,
        SoundnessMode,
    };
    use sace_model::{
        Container, ContainerId, Contract, DependencyEdge, Diagnostic, ProjectedContainer, Snapshot,
        SymbolId, SymbolVersion,
    };
    use std::collections::{BTreeMap, BTreeSet};

    const LANG: &str = "rust";
    const CTR: &str = "ctr_axum_src_util";
    const PERCENT: &str = "impl_percent_decoded_str";
    const MAP: &str = "impl_map_into_response";
    const PERCENT_NEW: &str = "percent_decoded_str_new";
    const MAP_NEW: &str = "map_into_response_new";

    /// Body-derived adapter with no language rules: only the core scope checks apply.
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
            _snapshot: &Snapshot,
            _container_id: &ContainerId,
        ) -> Result<ProjectedContainer, String> {
            Ok(ProjectedContainer {
                files: BTreeMap::new(),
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

    fn symbol(
        id: &str,
        kind: &str,
        name: &str,
        parent: Option<&str>,
        body: &str,
        order_rank: u64,
    ) -> SymbolVersion {
        let mut sv = SymbolVersion {
            symbol_id: id.into(),
            alive: true,
            language: LANG.into(),
            kind: kind.into(),
            display_name: name.into(),
            namespace: "value".into(),
            container_id: CTR.into(),
            parent_id: parent.map(Into::into),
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

    /// `axum/src/util.rs`: two `impl` blocks, each with its own `pub fn new`.
    fn util_rs_store() -> MemoryStore {
        let symbols = [
            symbol(
                PERCENT,
                "impl",
                "PercentDecodedStr",
                None,
                "impl PercentDecodedStr {}",
                1,
            ),
            symbol(
                PERCENT_NEW,
                "method",
                "new",
                Some(PERCENT),
                "pub(crate) fn new<S>(s: S) -> Option<Self> { todo() }",
                2,
            ),
            symbol(
                MAP,
                "impl",
                "MapIntoResponse",
                None,
                "impl<F> MapIntoResponse<F> {}",
                3,
            ),
            symbol(
                MAP_NEW,
                "method",
                "new",
                Some(MAP),
                "pub(crate) fn new(inner: F) -> Self { Self { inner } }",
                4,
            ),
        ];
        let mut container = Container::new(CTR, LANG, "module", "axum/src/util.rs", false);
        container.members = symbols.iter().map(|sv| sv.symbol_id.clone()).collect();
        container.rehash();
        let syms = symbols
            .into_iter()
            .map(|sv| (sv.symbol_id.clone(), sv))
            .collect();
        let ctrs = BTreeMap::from([(CTR.to_string(), container)]);
        MemoryStore::init_with_root(Snapshot::from_maps(syms, ctrs), "main").0
    }

    fn head_symbol(store: &MemoryStore, id: &str) -> SymbolVersion {
        let cid = store.get_ref("main").expect("main ref");
        let snap = store.get_commit(&cid).expect("head commit").snapshot_id;
        store
            .get_symbol_in_snapshot(&snap, id)
            .expect("symbol lookup")
            .expect("symbol exists")
    }

    fn edit_body(store: &mut MemoryStore, id: &str, body: &str) -> Result<(), CommitError> {
        let mut engine = CommitEngine::new(2);
        let tx = engine.begin_tx(store, "agent", "main")?;
        let mut next = head_symbol(store, id);
        next.body = body.into();
        engine.stage_write(&*store, &BodyAdapter, tx, next, BTreeSet::new())?;
        engine.commit(store, &BodyAdapter, tx).map(|_| ())
    }

    #[test]
    fn editing_same_named_methods_of_sibling_impls_commits() {
        let mut store = util_rs_store();
        edit_body(
            &mut store,
            PERCENT_NEW,
            "pub(crate) fn new<S>(s: S) -> Option<Self> { decode(s) }",
        )
        .expect("editing PercentDecodedStr::new is not a scope collision");
        edit_body(
            &mut store,
            MAP_NEW,
            "pub(crate) fn new(inner: F) -> Self { Self { inner: inner } }",
        )
        .expect("editing MapIntoResponse::new is not a scope collision");
        assert!(head_symbol(&store, PERCENT_NEW).body.contains("decode(s)"));
        assert!(head_symbol(&store, MAP_NEW).body.contains("inner: inner"));
    }

    #[test]
    fn second_new_in_the_same_impl_is_still_a_scope_collision() {
        let mut store = util_rs_store();
        let mut engine = CommitEngine::new(2);
        let tx = engine
            .begin_tx(&mut store, "agent", "main")
            .expect("begin_tx");
        let dup = symbol(
            "percent_decoded_str_new_2",
            "method",
            "new",
            Some(PERCENT),
            "pub fn new() -> Self { Self::default() }",
            5,
        );
        match engine.stage_create_symbol(&store, &BodyAdapter, tx, dup.clone(), None) {
            Err(CommitError::ScopeCollision { key, existing }) => {
                assert_eq!(existing, PERCENT_NEW);
                assert_eq!(key.parent_id.as_deref(), Some(PERCENT));
                assert_eq!(
                    key.to_string(),
                    format!("({CTR}, value, new) under parent `{PERCENT}`")
                );
            }
            other => panic!("expected ScopeCollision with {PERCENT_NEW}, got {other:?}"),
        }

        // Staging the duplicate as a plain write is caught by Phase 1 at commit.
        engine
            .stage_write(&store, &BodyAdapter, tx, dup, BTreeSet::new())
            .expect("stage_write defers scope checks to commit");
        match engine.commit(&mut store, &BodyAdapter, tx) {
            Err(CommitError::ValidationFailed(diags)) => assert!(
                diags
                    .iter()
                    .any(|d| d.symbol_id == "percent_decoded_str_new_2"
                        && d.message.contains(&format!("under parent `{PERCENT}`"))
                        && d.message.contains(PERCENT_NEW)),
                "{diags:?}"
            ),
            other => panic!("expected ValidationFailed, got {other:?}"),
        }
    }

    #[test]
    fn concurrent_creates_collide_only_under_the_same_parent() {
        let mut store = util_rs_store();
        let mut engine = CommitEngine::new(2);
        let create =
            |engine: &mut CommitEngine, store: &mut MemoryStore, id: &str, parent: &str| {
                let tx = engine.begin_tx(store, id, "main").expect("begin_tx");
                engine
                    .stage_create_symbol(
                        &*store,
                        &BodyAdapter,
                        tx,
                        symbol(
                            id,
                            "method",
                            "from_parts",
                            Some(parent),
                            "fn from_parts() {}",
                            9,
                        ),
                        None,
                    )
                    .expect("no collision at the tx base");
                tx
            };
        // Three concurrent txs, all based on the same HEAD.
        let a = create(&mut engine, &mut store, "a_percent_from_parts", PERCENT);
        let b = create(&mut engine, &mut store, "b_map_from_parts", MAP);
        let c = create(&mut engine, &mut store, "c_percent_from_parts", PERCENT);

        engine
            .commit(&mut store, &BodyAdapter, a)
            .expect("first create lands");
        engine
            .commit(&mut store, &BodyAdapter, b)
            .expect("same name under a different impl lands");
        match engine.commit(&mut store, &BodyAdapter, c) {
            Err(CommitError::ScopeCollision { key, existing }) => {
                assert_eq!(existing, "a_percent_from_parts");
                assert_eq!(key.parent_id.as_deref(), Some(PERCENT));
            }
            other => panic!("expected Phase 2 ScopeCollision, got {other:?}"),
        }
    }
}
