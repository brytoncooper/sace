//! Deterministic Simulation Testing (DST) harness & rich `MockAdapter` for `sace-engine`.
//!
//! Every random choice is driven by a single `u64` seed (`SplitMix64`), so any failing
//! interleaving replays identically.

use sace_engine::{
    CommitEngine, CommitError, CompatClass, LanguageAdapter, MemoryStore, MergeEngine,
    MergeOutcome, ObjectStore, SoundnessMode, StoreError, WarningCursor,
};
use sace_model::{
    Container, ContainerId, Contract, DependencyEdge, Diagnostic, EdgeKind, ProjectedContainer,
    Snapshot, SymbolId, SymbolVersion,
};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use thiserror::Error;

/// Deterministic `SplitMix64` PRNG (zero OS entropy, reproducible across all platforms).
#[derive(Debug, Clone)]
pub struct SplitMix64 {
    state: u64,
}

impl SplitMix64 {
    pub fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    pub fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    pub fn gen_range(&mut self, upper: usize) -> usize {
        if upper == 0 {
            return 0;
        }
        // Identical to `(next as usize) % upper` on 64-bit targets (seeds replay unchanged).
        let upper64 = u64::try_from(upper).unwrap_or(u64::MAX);
        usize::try_from(self.next_u64() % upper64).unwrap_or(0)
    }

    pub fn gen_bool(&mut self) -> bool {
        (self.next_u64() & 1) == 1
    }
}

/// Structured body payload understood by [`MockAdapter`], modeling:
/// - Expected contract surfaces per callee (`expected_contracts`)
/// - Fragile callers (break on any contract change)
/// - Local variable names (trigger same-container shadowing)
/// - Required structural child symbol (e.g. `class Foo implements Bar`)
/// - Init-order prerequisite (`init_dep`, must have lower `order_rank` in same container)
/// - Multi-dependency interaction rule (`pair_compatible`: requires two callees' surfaces
///   to not be `"A"` and `"B"` simultaneously — testing the Lean 4 `combine(f(), k())` finding!)
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct MockBody {
    pub expected_contracts: BTreeMap<SymbolId, String>,
    pub fragile: bool,
    pub locals: BTreeSet<String>,
    pub needs_child: Option<SymbolId>,
    pub derives_from: Option<SymbolId>,
    pub init_dep: Option<SymbolId>,
    pub pair_compatible: Option<(SymbolId, SymbolId)>,
}

impl MockBody {
    /// JSON encoding used as the mock symbol body. A `MockBody` (derive-`Serialize`, `String`
    /// keys only) cannot fail to serialize; the empty-body fallback decodes as the default.
    pub fn encode(&self) -> String {
        serde_json::to_string(self).unwrap_or_default()
    }

    pub fn decode(s: &str) -> Self {
        if s.is_empty() {
            return Self::default();
        }
        serde_json::from_str(s).unwrap_or_default()
    }

    /// The dependency edges this body declares (calls, required child, derived contract, pair
    /// callees): the edges [`make_symbol`] stores and [`MockAdapter`]'s `analyze_symbol`
    /// re-extracts after a body edit, so a newly added call is an edge the engine follows.
    pub fn dependency_edges(&self) -> BTreeSet<DependencyEdge> {
        let mut refs = BTreeSet::new();
        for callee in self.expected_contracts.keys() {
            refs.insert(DependencyEdge {
                to: callee.clone(),
                kind: EdgeKind::Calls,
            });
        }
        if let Some(c) = &self.needs_child {
            refs.insert(DependencyEdge {
                to: c.clone(),
                kind: EdgeKind::Implements,
            });
        }
        if let Some(d) = &self.derives_from {
            refs.insert(DependencyEdge {
                to: d.clone(),
                kind: EdgeKind::DerivesContract,
            });
        }
        if let Some((a, b)) = &self.pair_compatible {
            refs.insert(DependencyEdge {
                to: a.clone(),
                kind: EdgeKind::Calls,
            });
            refs.insert(DependencyEdge {
                to: b.clone(),
                kind: EdgeKind::Calls,
            });
        }
        refs
    }
}

/// Rich language adapter exercising every axiom in `proofs/SACE/Adapter.lean`.
#[derive(Debug, Clone)]
pub struct MockAdapter {
    pub mode: SoundnessMode,
}

impl MockAdapter {
    pub fn sound() -> Self {
        Self {
            mode: SoundnessMode::StaticSound,
        }
    }

    pub fn dynamic() -> Self {
        Self {
            mode: SoundnessMode::DynamicPartial,
        }
    }

    fn parse_major(surface: &str) -> &str {
        surface.split('.').next().unwrap_or(surface)
    }

    /// Global whole-snapshot oracle (NEVER called by the protocol; used ONLY by DST assertions!).
    pub fn assert_global_valid(&self, snap: &Snapshot) -> Result<(), Vec<Diagnostic>> {
        let all_live: BTreeSet<SymbolId> = snap.live_symbols().map(|(id, _)| id.clone()).collect();
        // Check unconditional core invariants first (refs alive + namespace-aware scope unique)
        for (sid, sv) in snap.live_symbols() {
            for dep in sv.resolved_deps() {
                if !snap.symbols.get(&dep).is_some_and(|d| d.alive) {
                    return Err(vec![Diagnostic {
                        symbol_id: sid.clone(),
                        line: 1,
                        message: format!("global oracle: dangling ref `{dep}`"),
                        suggestion: None,
                    }]);
                }
            }
            for (oid, other) in snap.live_symbols() {
                if oid != sid && other.scope_key() == sv.scope_key() {
                    return Err(vec![Diagnostic {
                        symbol_id: sid.clone(),
                        line: 1,
                        message: format!("global oracle: duplicate scope key {:?}", sv.scope_key()),
                        suggestion: None,
                    }]);
                }
            }
        }
        self.validate_scoped(snap, &all_live)
    }
}

impl LanguageAdapter for MockAdapter {
    fn language(&self) -> &'static str {
        "mock"
    }

    fn soundness_mode(&self) -> SoundnessMode {
        self.mode
    }

    fn compute_derived_writes(
        &self,
        snapshot: &Snapshot,
        writes: &BTreeMap<SymbolId, SymbolVersion>,
    ) -> BTreeMap<SymbolId, SymbolVersion> {
        let mut derived = BTreeMap::new();
        for (sid, sv) in snapshot.live_symbols() {
            if writes.contains_key(sid) {
                continue;
            }
            let body = MockBody::decode(&sv.body);
            if let Some(src_id) = &body.derives_from
                && let Some(src_written) = writes.get(src_id)
                && src_written.alive
                && src_written.contract != sv.contract
            {
                let mut updated = sv.clone();
                updated.contract = src_written.contract.clone();
                updated.rehash();
                derived.insert(sid.clone(), updated);
            }
        }
        derived
    }

    /// Keeps the stored edges and contract (the mock's contract is not body-derived), plus every
    /// edge the current body declares: a `write_symbol` that adds a call must add its edge, or a
    /// dependency-closure slice (`ObjectStore::get_closure_snapshot` on a delta store) would omit
    /// the callee that `validate_scoped` checks. Stored edges are never dropped (fail-closed).
    fn analyze_symbol(
        &self,
        _overlay_snapshot: &Snapshot,
        symbol: &SymbolVersion,
    ) -> Result<(BTreeSet<DependencyEdge>, Contract), String> {
        let mut refs = symbol.refs.clone();
        refs.extend(MockBody::decode(&symbol.body).dependency_edges());
        Ok((refs, symbol.contract.clone()))
    }

    fn classify_compat(&self, old: &Contract, new: &Contract) -> CompatClass {
        if old.contract_hash == new.contract_hash {
            CompatClass::Identical
        } else if self.mode == SoundnessMode::DynamicPartial {
            CompatClass::Unknown
        } else if Self::parse_major(&old.surface) == Self::parse_major(&new.surface) {
            CompatClass::Compatible
        } else {
            CompatClass::Breaking
        }
    }

    fn impacted(&self, snapshot: &Snapshot, target: &SymbolId) -> BTreeSet<SymbolId> {
        let mut out = BTreeSet::new();
        for (sid, sv) in snapshot.live_symbols() {
            if sv.resolved_deps().contains(target) {
                out.insert(sid.clone());
                continue;
            }
            let body = MockBody::decode(&sv.body);
            if body.needs_child.as_ref() == Some(target)
                || body.derives_from.as_ref() == Some(target)
                || body.init_dep.as_ref() == Some(target)
            {
                out.insert(sid.clone());
            }
            if let Some((a, b)) = &body.pair_compatible
                && (a == target || b == target)
            {
                out.insert(sid.clone());
            }
        }
        out
    }

    fn validate_scoped(
        &self,
        overlay: &Snapshot,
        to_check: &BTreeSet<SymbolId>,
    ) -> Result<(), Vec<Diagnostic>> {
        let mut diags = Vec::new();
        for sid in to_check {
            let Some(sv) = overlay.symbols.get(sid) else {
                continue;
            };
            if !sv.alive {
                continue;
            }
            let body = MockBody::decode(&sv.body);

            // 1. Outgoing calls: contract compatibility + same-container shadowing
            for (callee_id, expected_surface) in &body.expected_contracts {
                match overlay.symbols.get(callee_id) {
                    Some(callee) if callee.alive => {
                        let same_scope = sv.container_id == callee.container_id
                            && sv.namespace == callee.namespace;
                        if same_scope && body.locals.contains(&callee.display_name) {
                            diags.push(Diagnostic {
                                symbol_id: sid.clone(),
                                line: 1,
                                message: format!(
                                    "local `{}` shadows same-container callee `{callee_id}`",
                                    callee.display_name
                                ),
                                suggestion: Some("rename local or callee".into()),
                            });
                        }
                        if self.mode == SoundnessMode::StaticSound {
                            let ok = if body.fragile {
                                &callee.contract.surface == expected_surface
                            } else {
                                Self::parse_major(&callee.contract.surface)
                                    == Self::parse_major(expected_surface)
                            };
                            if !ok {
                                diags.push(Diagnostic {
                                    symbol_id: sid.clone(),
                                    line: 1,
                                    message: format!(
                                        "contract mismatch calling `{callee_id}`: expected `{expected_surface}`, got `{}`",
                                        callee.contract.surface
                                    ),
                                    suggestion: Some(format!("adapt `{sid}` to `{}`", callee.contract.surface)),
                                });
                            }
                        }
                    }
                    _ => {
                        diags.push(Diagnostic {
                            symbol_id: sid.clone(),
                            line: 1,
                            message: format!("call to missing/deleted symbol `{callee_id}`"),
                            suggestion: None,
                        });
                    }
                }
            }

            if self.mode == SoundnessMode::StaticSound {
                // 2. Structural parent/child requirement
                if let Some(req_child) = &body.needs_child {
                    let ok = overlay
                        .symbols
                        .get(req_child)
                        .is_some_and(|c| c.alive && c.parent_id.as_ref() == Some(sid));
                    if !ok {
                        diags.push(Diagnostic {
                            symbol_id: sid.clone(),
                            line: 1,
                            message: format!("missing required child symbol `{req_child}`"),
                            suggestion: None,
                        });
                    }
                }

                // 3. Intra-container derived contract consistency
                if let Some(src_id) = &body.derives_from {
                    let ok = overlay
                        .symbols
                        .get(src_id)
                        .is_some_and(|src| src.alive && src.contract == sv.contract);
                    if !ok {
                        diags.push(Diagnostic {
                            symbol_id: sid.clone(),
                            line: 1,
                            message: format!("derived contract out of sync with `{src_id}`"),
                            suggestion: None,
                        });
                    }
                }

                // 4. Container evaluation order (`init_dep` must precede `sv` in same order-sensitive container)
                if let Some(dep_id) = &body.init_dep {
                    let sensitive = overlay
                        .containers
                        .get(&sv.container_id)
                        .is_some_and(|c| c.ordering_sensitive);
                    if sensitive {
                        let ok = overlay.symbols.get(dep_id).is_some_and(|d| {
                            d.alive
                                && (d.container_id != sv.container_id
                                    || d.order_rank < sv.order_rank)
                        });
                        if !ok {
                            diags.push(Diagnostic {
                                symbol_id: sid.clone(),
                                line: 1,
                                message: format!(
                                    "init order violation: `{dep_id}` must precede `{sid}`"
                                ),
                                suggestion: None,
                            });
                        }
                    }
                }

                // 5. Multi-dependency interaction rule (`combine(f(), k())` Lean 4 finding!)
                if let Some((a_id, b_id)) = &body.pair_compatible
                    && let (Some(a), Some(b)) =
                        (overlay.symbols.get(a_id), overlay.symbols.get(b_id))
                    && a.alive
                    && b.alive
                {
                    let sa = a.contract.surface.as_str();
                    let sb = b.contract.surface.as_str();
                    if (sa == "1.A" && sb == "1.B") || (sa == "1.B" && sb == "1.A") {
                        diags.push(Diagnostic {
                            symbol_id: sid.clone(),
                            line: 1,
                            message: format!(
                                "multi-dependency type conflict between `{a_id}` ({sa}) and `{b_id}` ({sb})"
                            ),
                            suggestion: None,
                        });
                    }
                }
            }
        }
        if diags.is_empty() { Ok(()) } else { Err(diags) }
    }

    fn project_container(
        &self,
        snapshot: &Snapshot,
        container_id: &ContainerId,
    ) -> Result<ProjectedContainer, String> {
        let ctr = snapshot
            .containers
            .get(container_id)
            .ok_or_else(|| format!("container not found: {container_id}"))?;
        let mut out = format!(
            "// {} — snapshot {}\n",
            sace_engine::slice::GENERATED_BANNER_MARKER,
            snapshot.snapshot_id
        );
        let mut syms: Vec<&SymbolVersion> = snapshot
            .live_symbols()
            .filter(|(_, sv)| &sv.container_id == container_id)
            .map(|(_, sv)| sv)
            .collect();
        syms.sort_by_key(|sv| (sv.order_rank, sv.symbol_id.clone()));
        for sv in syms {
            let _ = writeln!(
                out,
                "// @sym {} ({}:{}) {}",
                sv.symbol_id, sv.namespace, sv.display_name, sv.contract.surface
            );
        }
        let mut files = BTreeMap::new();
        files.insert(ctr.path_meta.clone(), out);
        Ok(ProjectedContainer {
            files,
            maps: BTreeMap::new(),
        })
    }

    /// The `mock` language's public visibilities: every word the DST fixtures use for an
    /// exported symbol.
    fn is_public(&self, symbol: &SymbolVersion) -> bool {
        sace_engine::visibility_is_one_of(&symbol.visibility, MOCK_PUBLIC_VISIBILITIES)
    }

    /// The `mock` language's test-disabling markers (its fixtures borrow several languages'
    /// spellings).
    fn skipped_test_markers(&self, symbol: &SymbolVersion) -> usize {
        sace_engine::count_markers(&symbol.body, MOCK_SKIP_MARKERS)
    }
}

/// `visibility` values the `mock` language treats as public.
const MOCK_PUBLIC_VISIBILITIES: &[&str] = &["pub", "public", "export", "exported", "open"];

/// Test-disabling markers of the `mock` language.
const MOCK_SKIP_MARKERS: &[&str] = &[
    "#[ignore]",
    ".skip(",
    "pytest.mark.skip",
    "xfail",
    "#[ignore ",
];

/// Build a canonical symbol helper for tests and DST.
#[expect(
    clippy::too_many_arguments,
    reason = "test-fixture constructor: one argument per SymbolVersion field the suites vary"
)]
pub fn make_symbol(
    symbol_id: &str,
    display_name: &str,
    namespace: &str,
    container_id: &str,
    contract_surface: &str,
    body: &MockBody,
    order_rank: u64,
    parent_id: Option<&str>,
) -> SymbolVersion {
    let mut refs = body.dependency_edges();
    if let Some(p) = parent_id {
        refs.insert(DependencyEdge {
            to: p.to_string(),
            kind: EdgeKind::ChildOf,
        });
    }
    let mut sv = SymbolVersion {
        symbol_id: symbol_id.to_string(),
        alive: true,
        language: "mock".to_string(),
        kind: "function".to_string(),
        display_name: display_name.to_string(),
        namespace: namespace.to_string(),
        container_id: container_id.to_string(),
        parent_id: parent_id.map(ToString::to_string),
        visibility: "exported".to_string(),
        body: body.encode(),
        doc: String::new(),
        contract: Contract::new("mock", contract_surface),
        refs,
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

/// One deterministic simulation run: same config => identical interleaving, on every platform.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SimConfig {
    pub seed: u64,
    pub steps: usize,
    pub mode: SoundnessMode,
}

impl SimConfig {
    pub fn run(self) -> Result<SimSummary, SimError> {
        run_seeded_dst(self.seed, self.steps, self.mode)
    }
}

/// Counters from a completed run (every global invariant held after every step).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SimSummary {
    pub steps: usize,
    pub txs_opened: usize,
    pub commits_attempted: usize,
    pub rebases: usize,
    pub merges: usize,
    pub gc_sweeps: usize,
    pub warning_checks: usize,
}

/// Why a simulation run stopped: an engine/store error, or a violated global invariant.
#[derive(Debug, Error)]
pub enum SimError {
    #[error("seed={seed} step={step}: store error: {source}")]
    Store {
        seed: u64,
        step: usize,
        #[source]
        source: StoreError,
    },
    #[error("seed={seed} step={step}: commit engine error: {source}")]
    Commit {
        seed: u64,
        step: usize,
        #[source]
        source: CommitError,
    },
    #[error("seed={seed} step={step}: invariant violated: {message}")]
    Invariant {
        seed: u64,
        step: usize,
        message: String,
    },
}

/// Run a full seeded deterministic simulation exercising commits, `rebase_tx`, N-way merges,
/// offline GC sweeps, and piggybacked warning cursors, checking ALL global invariants after
/// every step. Returns the first violation (with its seed and step) instead of panicking.
pub fn run_seeded_dst(
    seed: u64,
    steps: usize,
    mode: SoundnessMode,
) -> Result<SimSummary, SimError> {
    let store_err = |step: usize| move |source: StoreError| SimError::Store { seed, step, source };
    let commit_err =
        |step: usize| move |source: CommitError| SimError::Commit { seed, step, source };
    let violated = |step: usize, message: String| SimError::Invariant {
        seed,
        step,
        message,
    };
    let mut summary = SimSummary {
        steps,
        ..SimSummary::default()
    };
    let mut rng = SplitMix64::new(seed);
    let adapter = MockAdapter { mode };

    let mut syms = BTreeMap::new();
    syms.insert(
        "f".into(),
        make_symbol("f", "f", "val", "m1", "1.0", &MockBody::default(), 1, None),
    );
    syms.insert(
        "k".into(),
        make_symbol("k", "k", "val", "m1", "1.0", &MockBody::default(), 2, None),
    );
    let mut g_body = MockBody::default();
    g_body.expected_contracts.insert("f".into(), "1.0".into());
    g_body.init_dep = Some("f".into());
    g_body.pair_compatible = Some(("f".into(), "k".into()));
    syms.insert(
        "g".into(),
        make_symbol("g", "g", "val", "m1", "1.0", &g_body, 5, None),
    );

    let mut ctrs = BTreeMap::new();
    ctrs.insert(
        "m1".into(),
        Container::new("m1", "mock", "module", "m1.mock", true),
    );
    ctrs.insert(
        "m2".into(),
        Container::new("m2", "mock", "module", "m2.mock", true),
    );

    let root = Snapshot::from_maps(syms, ctrs);
    let (mut store, root_cid) = MemoryStore::init_with_root(root, "main");
    for b in ["b1", "b2", "b3", "b4"] {
        store
            .cas_ref(b, None, root_cid.clone())
            .map_err(store_err(0))?;
    }

    let mut engine = CommitEngine::new(2);
    let mut active_txs: Vec<u64> = Vec::new();
    let mut cursor = WarningCursor::new(2);
    let mut seen_warnings: BTreeSet<(String, String)> = BTreeSet::new();
    let mut next_sym_idx = 0u64;

    let refs = ["main", "b1", "b2", "b3", "b4"];

    for step in 0..steps {
        let action = rng.gen_range(8);
        match action {
            // 0: Open new transaction on a random ref
            0 => {
                let r = refs[rng.gen_range(refs.len())];
                let agent = format!("agent-{}", rng.gen_range(5));
                let tx_id = engine
                    .begin_tx(&mut store, agent, r)
                    .map_err(commit_err(step))?;
                active_txs.push(tx_id);
                summary.txs_opened += 1;
            }
            // 1..=2: Stage a random mutation on an active transaction
            1 | 2 if !active_txs.is_empty() => {
                let tx_id = active_txs[rng.gen_range(active_txs.len())];
                let base_id = engine
                    .active_tx(tx_id)
                    .ok_or_else(|| violated(step, format!("active tx {tx_id} has no handle")))?
                    .base_snapshot_id
                    .clone();
                let base_snap = store.get_snapshot(&base_id).map_err(store_err(step))?;
                let mut touched = BTreeSet::new();
                match rng.gen_range(5) {
                    // Compatible or breaking contract update on f or k
                    0 => {
                        let target = if rng.gen_bool() { "f" } else { "k" };
                        if let Some(mut sv) = base_snap.symbols.get(target).cloned() {
                            let new_surface = match rng.gen_range(4) {
                                0 => "1.A".to_string(),
                                1 => "1.B".to_string(),
                                2 => format!("1.{}", step + 1),
                                _ => format!("{}.0", step + 2),
                            };
                            sv.contract = Contract::new("mock", new_surface);
                            let _ = engine.stage_write(&store, &adapter, tx_id, sv, touched);
                        }
                    }
                    // Rename or move f/k/g
                    1 => {
                        let target = ["f", "k", "g"][rng.gen_range(3)];
                        if let Some(sv) = base_snap.symbols.get(target) {
                            let next = if rng.gen_bool() {
                                sv.renamed(format!("n{}", rng.gen_range(3)))
                            } else {
                                let dst = if sv.container_id == "m1" { "m2" } else { "m1" };
                                touched.insert(sv.container_id.clone());
                                touched.insert(dst.to_string());
                                sv.moved(dst)
                            };
                            let _ = engine.stage_write(&store, &adapter, tx_id, next, touched);
                        }
                    }
                    // Create fresh symbol (possibly colliding name or distinct namespace)
                    2 => {
                        next_sym_idx += 1;
                        let sid = format!("s{next_sym_idx}");
                        let name = format!("n{}", rng.gen_range(3));
                        let ns = if rng.gen_bool() { "val" } else { "typ" };
                        let ctr = if rng.gen_bool() { "m1" } else { "m2" };
                        let mut body = MockBody::default();
                        if rng.gen_bool()
                            && let Some(f) = base_snap.symbols.get("f")
                        {
                            body.expected_contracts
                                .insert("f".into(), f.contract.surface.clone());
                        }
                        let sv = make_symbol(
                            &sid,
                            &name,
                            ns,
                            ctr,
                            "1.0",
                            &body,
                            10 + next_sym_idx,
                            None,
                        );
                        touched.insert(ctr.to_string());
                        let _ = engine.stage_write(&store, &adapter, tx_id, sv, touched);
                    }
                    // Reorder f or g inside m1
                    3 => {
                        let target = if rng.gen_bool() { "f" } else { "g" };
                        if let Some(mut sv) = base_snap.symbols.get(target).cloned() {
                            sv.order_rank = u64::try_from(rng.gen_range(7) + 1).unwrap_or(1);
                            touched.insert(sv.container_id.clone());
                            let _ = engine.stage_write(&store, &adapter, tx_id, sv, touched);
                        }
                    }
                    // Edit g's body (locals or expected contract)
                    _ => {
                        if let Some(mut sv) = base_snap.symbols.get("g").cloned() {
                            let mut body = MockBody::decode(&sv.body);
                            if rng.gen_bool() {
                                body.locals.insert(format!("n{}", rng.gen_range(3)));
                            } else if let Some(f) = base_snap.symbols.get("f") {
                                body.expected_contracts
                                    .insert("f".into(), f.contract.surface.clone());
                            }
                            sv.body = body.encode();
                            let _ = engine.stage_write(&store, &adapter, tx_id, sv, touched);
                        }
                    }
                }
            }
            // 3: Interactive `rebase_tx`. A genuine concurrent double edit fails closed (issue
            // #63): the tx must stay open on its old base with its staged writes untouched.
            3 if !active_txs.is_empty() => {
                let tx_id = active_txs[rng.gen_range(active_txs.len())];
                let before = engine.checkpoint_tx(tx_id).map_err(commit_err(step))?;
                match engine.rebase_tx(&mut store, &adapter, tx_id) {
                    Ok(_) => summary.rebases += 1,
                    Err(CommitError::WriteConflict(_)) => {
                        let after = engine.active_tx(tx_id).ok_or_else(|| {
                            violated(step, format!("fail-closed rebase closed tx {tx_id}"))
                        })?;
                        if after.base_commit != before.base_commit
                            || after.base_snapshot_id != before.base_snapshot_id
                            || after.writes != before.writes
                        {
                            return Err(violated(
                                step,
                                format!("fail-closed rebase of tx {tx_id} mutated it"),
                            ));
                        }
                    }
                    Err(e) => return Err(commit_err(step)(e)),
                }
            }
            // 4: Commit transaction
            4 if !active_txs.is_empty() => {
                let idx = rng.gen_range(active_txs.len());
                let tx_id = active_txs.remove(idx);
                let committed = engine.commit(&mut store, &adapter, tx_id).is_ok();
                // Tx survival: only success (or `abort`) closes a tx; a rejection keeps it open.
                if engine.active_tx(tx_id).is_some() == committed {
                    return Err(violated(
                        step,
                        format!("tx {tx_id} open-state wrong after commit (ok={committed})"),
                    ));
                }
                if !committed {
                    engine.abort(&mut store, tx_id).map_err(commit_err(step))?;
                }
                summary.commits_attempted += 1;
            }
            // 5: N-way merge (2, 3, or 4 branches!) into `main`
            5 => {
                let k = 2 + rng.gen_range(3); // 2, 3, or 4 branches
                let mut chosen = Vec::new();
                for _ in 0..k {
                    let r = refs[rng.gen_range(refs.len())];
                    chosen.push(store.get_ref(r).map_err(store_err(step))?);
                }
                // Check order-independence (commutativity) on reversed order!
                let mut rev = chosen.clone();
                rev.reverse();
                let o1 = MergeEngine::merge_commits(&store, &adapter, &chosen)
                    .map_err(store_err(step))?;
                let o2 =
                    MergeEngine::merge_commits(&store, &adapter, &rev).map_err(store_err(step))?;
                if o1 != o2 {
                    return Err(violated(step, "N-way merge violated commutativity".into()));
                }
                if let MergeOutcome::Merged(ref merged) = o1 {
                    adapter
                        .assert_global_valid(merged)
                        .map_err(|e| violated(step, format!("merged snapshot invalid: {e:?}")))?;
                }
                summary.merges += 1;
                let _ = MergeEngine::merge_into_ref(
                    &mut store,
                    &adapter,
                    &chosen,
                    "main",
                    "merger",
                    &sace_engine::PolicyContext::TrustedImport,
                );
            }
            // 6: Concurrent offline GC sweep!
            6 => {
                let _ = store.gc_sweep();
                summary.gc_sweeps += 1;
            }
            // 7: Piggybacked warning cursor check on `main`
            _ => {
                let (_, head_snap) = store.head_snapshot("main").map_err(store_err(step))?;
                summary.warning_checks += 1;
                let mut reads = BTreeSet::new();
                if rng.gen_bool() {
                    reads.insert(["f", "k", "g"][rng.gen_range(3)].to_string());
                }
                let delivery = cursor.on_tool_call(&head_snap, &reads);
                for item in &delivery.shown {
                    let pair = (item.symbol_id.clone(), item.current_version.clone());
                    if !seen_warnings.insert(pair.clone()) {
                        return Err(violated(
                            step,
                            format!("duplicate stale warning delivered: {pair:?}"),
                        ));
                    }
                }
            }
        }

        // ── GLOBAL INVARIANT ASSERTIONS AFTER EVERY SINGLE STEP ──
        // 1. Every ref points to an existing snapshot & satisfies global validity
        for r in refs {
            let (_, snap) = store
                .head_snapshot(r)
                .map_err(|e| violated(step, format!("dangling ref `{r}`: {e}")))?;
            adapter
                .assert_global_valid(&snap)
                .map_err(|e| violated(step, format!("ref `{r}` unsound: {e:?}")))?;
        }
        // 2. Every active transaction's pinned base snapshot still exists in `objects` (GC safety!)
        for &tx_id in &active_txs {
            let base_id = &engine
                .active_tx(tx_id)
                .ok_or_else(|| violated(step, format!("active tx {tx_id} has no handle")))?
                .base_snapshot_id;
            if !store.has_snapshot(base_id) {
                return Err(violated(
                    step,
                    format!("GC collected pinned base snapshot of tx {tx_id}"),
                ));
            }
        }
    }
    Ok(summary)
}
