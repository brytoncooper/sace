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

mod disk_drift_no_silent_caps {
    #![allow(
        clippy::expect_used,
        clippy::unwrap_used,
        clippy::panic,
        reason = "test helpers abort on setup failure"
    )]

    use sace_engine::commit::load_check_slice_delta;
    use sace_engine::{
        CommitEngine, CompatClass, LanguageAdapter, MemoryStore, ObjectStore, SoundnessMode,
        StoreError,
    };
    use sace_model::{
        Commit, CommitId, Container, ContainerId, Contract, Diagnostic, ProjectedContainer,
        RefName, Snapshot, SnapshotId, SymbolId, SymbolVersion, VersionHash,
    };
    use std::collections::{BTreeMap, BTreeSet};
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Debug)]
    struct AuxAdapter {
        auxiliary: Vec<String>,
    }

    impl LanguageAdapter for AuxAdapter {
        fn language(&self) -> &'static str {
            "test"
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
            if old == new {
                CompatClass::Identical
            } else {
                CompatClass::Breaking
            }
        }
        fn impacted(&self, _snapshot: &Snapshot, _target: &SymbolId) -> BTreeSet<SymbolId> {
            BTreeSet::new()
        }
        fn validation_auxiliary_files(&self) -> Vec<String> {
            self.auxiliary.clone()
        }
        fn validate_scoped(
            &self,
            _overlay: &Snapshot,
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
                .ok_or_else(|| format!("missing {container_id}"))?;
            Ok(ProjectedContainer {
                files: BTreeMap::from([(ctr.path_meta.clone(), String::new())]),
                maps: BTreeMap::from([(ctr.path_meta.clone(), Vec::new())]),
            })
        }
    }

    /// Delta-capable store wrapper whose `get_closure_snapshot` strictly slices to `seed_containers`,
    /// making any silently dropped drift immediately visible in `check_slice`.
    struct DeltaSpyStore {
        inner: MemoryStore,
        drift_override: Option<BTreeSet<ContainerId>>,
        unbounded: bool,
        full_loads: AtomicUsize,
    }

    impl DeltaSpyStore {
        fn new(inner: MemoryStore) -> Self {
            Self {
                inner,
                drift_override: None,
                unbounded: false,
                full_loads: AtomicUsize::new(0),
            }
        }
    }

    impl ObjectStore for DeltaSpyStore {
        fn supports_delta_commit(&self) -> bool {
            true
        }
        fn get_snapshot(&self, id: &str) -> Result<Snapshot, StoreError> {
            self.full_loads.fetch_add(1, Ordering::Relaxed);
            self.inner.get_snapshot(id)
        }
        fn has_snapshot(&self, id: &str) -> bool {
            self.inner.has_snapshot(id)
        }
        fn put_snapshot(&mut self, snap: Snapshot) -> Result<SnapshotId, StoreError> {
            self.inner.put_snapshot(snap)
        }
        fn get_commit(&self, id: &str) -> Result<Commit, StoreError> {
            self.inner.get_commit(id)
        }
        fn put_commit(&mut self, commit: Commit) -> Result<CommitId, StoreError> {
            self.inner.put_commit(commit)
        }
        fn get_ref(&self, name: &str) -> Result<CommitId, StoreError> {
            self.inner.get_ref(name)
        }
        fn list_refs(&self) -> BTreeMap<RefName, CommitId> {
            self.inner.list_refs()
        }
        fn ancestors(&self, commit_id: &str) -> Result<BTreeSet<CommitId>, StoreError> {
            self.inner.ancestors(commit_id)
        }
        fn cas_ref(
            &mut self,
            name: &str,
            expected: Option<&str>,
            new: CommitId,
        ) -> Result<(), StoreError> {
            self.inner.cas_ref(name, expected, new)
        }
        fn pin_snapshot(&mut self, key: &str, snap_id: SnapshotId) -> Result<(), StoreError> {
            self.inner.pin_snapshot(key, snap_id)
        }
        fn narrow_pin(&mut self, key: &str, snap_id: SnapshotId) -> Result<(), StoreError> {
            self.inner.narrow_pin(key, snap_id)
        }
        fn unpin(&mut self, key: &str) {
            self.inner.unpin(key);
        }
        fn gc_sweep(&mut self) -> usize {
            self.inner.gc_sweep()
        }
        fn get_symbol_in_snapshot(
            &self,
            snapshot_id: &str,
            symbol_id: &str,
        ) -> Result<Option<SymbolVersion>, StoreError> {
            self.inner.get_symbol_in_snapshot(snapshot_id, symbol_id)
        }
        fn get_symbols_in_snapshot(
            &self,
            snapshot_id: &str,
            symbol_ids: &BTreeSet<SymbolId>,
        ) -> Result<BTreeMap<SymbolId, SymbolVersion>, StoreError> {
            self.inner.get_symbols_in_snapshot(snapshot_id, symbol_ids)
        }
        fn get_containers_in_snapshot(
            &self,
            snapshot_id: &str,
            container_ids: &BTreeSet<ContainerId>,
        ) -> Result<BTreeMap<ContainerId, Container>, StoreError> {
            self.inner
                .get_containers_in_snapshot(snapshot_id, container_ids)
        }
        fn container_paths_in_snapshot(
            &self,
            snapshot_id: &str,
        ) -> Result<BTreeSet<String>, StoreError> {
            self.inner.container_paths_in_snapshot(snapshot_id)
        }
        fn find_container_by_path_in_snapshot(
            &self,
            snapshot_id: &str,
            path: &str,
        ) -> Result<Option<ContainerId>, StoreError> {
            self.inner
                .find_container_by_path_in_snapshot(snapshot_id, path)
        }
        fn reverse_callers_in_snapshot(
            &self,
            snapshot_id: &str,
            symbol_id: &str,
        ) -> Result<BTreeSet<SymbolId>, StoreError> {
            self.inner
                .reverse_callers_in_snapshot(snapshot_id, symbol_id)
        }
        fn get_closure_snapshot(
            &self,
            snapshot_id: &str,
            seed_containers: &BTreeSet<ContainerId>,
        ) -> Result<Snapshot, StoreError> {
            let full = self.inner.get_snapshot(snapshot_id)?;
            let containers: BTreeMap<_, _> = full
                .containers
                .into_iter()
                .filter(|(cid, _)| seed_containers.contains(cid))
                .collect();
            let symbols: BTreeMap<_, _> = full
                .symbols
                .into_iter()
                .filter(|(_, sv)| containers.contains_key(&sv.container_id))
                .collect();
            Ok(Snapshot {
                snapshot_id: full.snapshot_id,
                symbols,
                containers,
            })
        }
        fn changed_containers_between(
            &self,
            base_snapshot_id: &str,
            target_snapshot_id: &str,
        ) -> Result<Option<BTreeSet<ContainerId>>, StoreError> {
            if self.unbounded {
                return Ok(None);
            }
            if let Some(drift) = &self.drift_override {
                return Ok(Some(drift.clone()));
            }
            if base_snapshot_id == target_snapshot_id {
                return Ok(Some(BTreeSet::new()));
            }
            Ok(None)
        }
        fn symbol_versions_in_snapshot(
            &self,
            snapshot_id: &str,
            symbol_ids: &BTreeSet<SymbolId>,
        ) -> Result<BTreeMap<SymbolId, VersionHash>, StoreError> {
            self.inner
                .symbol_versions_in_snapshot(snapshot_id, symbol_ids)
        }
    }

    fn make_snapshot(container_count: usize, include_config: bool) -> Snapshot {
        let mut symbols = BTreeMap::new();
        let mut containers = BTreeMap::new();
        for i in 0..container_count {
            let cid = format!("ctr_{i}");
            let sid = format!("sym_{i}");
            let mut sv = SymbolVersion {
                symbol_id: sid.clone(),
                alive: true,
                language: "test".into(),
                kind: "function".into(),
                display_name: format!("f{i}"),
                namespace: "value".into(),
                container_id: cid.clone(),
                parent_id: None,
                visibility: "pub".into(),
                body: format!("fn f{i}() {{}}"),
                doc: String::new(),
                contract: Contract::new("test", format!("fn f{i}()")),
                refs: BTreeSet::new(),
                order_rank: 1,
                body_hash: String::new(),
                version_hash: String::new(),
                body_commit: String::new(),
                meta_commit: String::new(),
                last_commit: String::new(),
                sym_ver: 0,
                source_line: None,
            };
            sv.rehash();
            let mut ctr = Container::new(&cid, "test", "module", format!("src/f{i}.test"), false);
            ctr.members = vec![sid.clone()];
            ctr.rehash();
            symbols.insert(sid, sv);
            containers.insert(cid, ctr);
        }
        if include_config {
            let cid = "ctr_cfg".to_string();
            let sid = "sym_cfg".to_string();
            let mut sv = SymbolVersion {
                symbol_id: sid.clone(),
                alive: true,
                language: "config".into(),
                kind: "document".into(),
                display_name: "Cargo.toml".into(),
                namespace: "file".into(),
                container_id: cid.clone(),
                parent_id: None,
                visibility: "pub".into(),
                body: "[package]\nname = \"demo\"\n".into(),
                doc: String::new(),
                contract: Contract::new("config", "Cargo.toml"),
                refs: BTreeSet::new(),
                order_rank: 1,
                body_hash: String::new(),
                version_hash: String::new(),
                body_commit: String::new(),
                meta_commit: String::new(),
                last_commit: String::new(),
                sym_ver: 0,
                source_line: None,
            };
            sv.rehash();
            let mut ctr = Container::new(&cid, "config", "toml", "Cargo.toml", true);
            ctr.members = vec![sid.clone()];
            ctr.rehash();
            symbols.insert(sid, sv);
            containers.insert(cid, ctr);
        }
        Snapshot::from_maps(symbols, containers)
    }

    #[test]
    fn drift_above_1024_containers_and_256_hops_is_never_silently_dropped() {
        let snap = make_snapshot(1100, false);
        let (mut mem, mut prev_cid) = MemoryStore::init_with_root(snap.clone(), "main");
        let mut prev_snap_id = snap.snapshot_id.clone();
        // Chain 265 commits (> old MAX_DRIFT_HOPS = 256) so the root walk must not truncate.
        for step in 1..=265u64 {
            let mut next = snap.clone();
            next.snapshot_id = format!("snap_step_{step}");
            prev_snap_id = mem.put_snapshot(next).unwrap();
            let c = Commit::new(
                vec![prev_cid.clone()],
                prev_snap_id.clone(),
                "agent",
                step,
                BTreeSet::new(),
            );
            let cid = mem.put_commit(c).unwrap();
            mem.cas_ref("main", Some(&prev_cid), cid.clone()).unwrap();
            prev_cid = cid;
        }

        let mut spy = DeltaSpyStore::new(mem);
        let all_drifted: BTreeSet<ContainerId> = (1..1100).map(|i| format!("ctr_{i}")).collect();
        spy.drift_override = Some(all_drifted);

        let adapter = AuxAdapter { auxiliary: vec![] };
        let mut engine = CommitEngine::new(1);
        let tx_id = engine.begin_tx(&mut spy, "agent", "main").unwrap();
        let mut edited = snap.symbols["sym_0"].clone();
        edited.body = "fn f0() { /* edit */ }".into();
        edited.rehash();
        engine
            .stage_write(&spy, &adapter, tx_id, edited, BTreeSet::new())
            .unwrap();
        let tx = engine.active_tx(tx_id).unwrap();
        let slice = load_check_slice_delta(&spy, &adapter, tx, &prev_snap_id).unwrap();
        assert_eq!(
            slice.check_slice.containers.len(),
            1100,
            "all 1,099 drifted containers (> old 1,024 cap) plus the edited container must be present"
        );
        assert_eq!(spy.full_loads.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn unbounded_drift_falls_back_to_full_snapshot_instead_of_dropping_drift() {
        let snap = make_snapshot(12, false);
        let (mem, _) = MemoryStore::init_with_root(snap.clone(), "main");
        let mut spy = DeltaSpyStore::new(mem);
        spy.unbounded = true;

        let adapter = AuxAdapter { auxiliary: vec![] };
        let mut engine = CommitEngine::new(1);
        let tx_id = engine.begin_tx(&mut spy, "agent", "main").unwrap();
        let mut edited = snap.symbols["sym_0"].clone();
        edited.body = "fn f0() { /* edit */ }".into();
        edited.rehash();
        engine
            .stage_write(&spy, &adapter, tx_id, edited, BTreeSet::new())
            .unwrap();
        let tx = engine.active_tx(tx_id).unwrap();
        let slice = load_check_slice_delta(&spy, &adapter, tx, &snap.snapshot_id).unwrap();
        assert_eq!(
            slice.check_slice.containers.len(),
            12,
            "unbounded drift must load the full snapshot rather than dropping drifted containers"
        );
        assert!(spy.full_loads.load(Ordering::Relaxed) >= 1);
    }

    #[test]
    fn auxiliary_config_edit_loads_tracked_sources_from_snapshot() {
        let snap = make_snapshot(4, true);
        let (mem, _) = MemoryStore::init_with_root(snap.clone(), "main");
        let mut spy = DeltaSpyStore::new(mem);
        spy.drift_override = Some(BTreeSet::new());

        let adapter = AuxAdapter {
            auxiliary: vec!["Cargo.toml".into()],
        };
        let mut engine = CommitEngine::new(1);
        let tx_id = engine.begin_tx(&mut spy, "agent", "main").unwrap();
        let mut edited = snap.symbols["sym_cfg"].clone();
        edited.body = "[package]\nname = \"demo\"\nversion = \"0.2.0\"\n".into();
        edited.rehash();
        engine
            .stage_write(&spy, &adapter, tx_id, edited, BTreeSet::new())
            .unwrap();
        let tx = engine.active_tx(tx_id).unwrap();
        let slice = load_check_slice_delta(&spy, &adapter, tx, &snap.snapshot_id).unwrap();
        assert_eq!(
            slice.check_slice.containers.len(),
            5,
            "editing a tracked auxiliary config must include tracked sources from the snapshot"
        );
    }
}
