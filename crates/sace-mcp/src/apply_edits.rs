use crate::{McpServer, ToolRequest, ToolResponse, WarningCursor, read_symbols::slim_symbol_value};
use sace_engine::{LanguageAdapter, ObjectStore, StoreError, TxHandle, WarningDelivery};
use sace_model::{SymbolId, SymbolVersion};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

/// Inputs shared by the stdio and HTTP orchestration paths.
#[derive(Debug, Deserialize)]
pub struct ApplyEditArgs {
    pub ref_name: String,
    pub base_commit: Option<String>,
    pub ops: Vec<Value>,
    pub message: Option<String>,
    pub test: Option<Value>,
    pub keep_tx_on_error: bool,
    agent_id: Option<String>,
}

/// A session's actual read values for one ref. A stale-warning notification is not a read.
#[derive(Debug, Clone, Default)]
pub struct ApplyReadSet(BTreeMap<SymbolId, (String, String)>);

/// Conflicting symbols and their fresh values at the HEAD that rejected an edit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ApplyConflict {
    pub code: &'static str,
    pub head_commit: String,
    pub conflicting_symbols: Vec<SymbolId>,
    pub fresh_symbols: Vec<Value>,
}

/// Warning delivery and observations used to guard one-shot writes.
#[derive(Debug, Clone)]
pub struct SessionCursor {
    pub(crate) warnings: WarningCursor,
    observations: BTreeMap<String, ApplyReadSet>,
    /// Standalone `sgp` handles and active ref of this session (#240).
    pub(crate) sgp: crate::sgp_session::SgpSessionState,
}

fn apply_error(error: impl Into<String>) -> ToolResponse {
    ToolResponse {
        ok: false,
        warnings: WarningDelivery::default(),
        result: json!({ "error": error.into(), "tx_alive": false }),
    }
}

impl ApplyEditArgs {
    /// Parse inputs before opening a tx. An inline run always targets that tx's overlay.
    pub fn parse(params: &Value) -> Result<Self, String> {
        let mut args = params
            .as_object()
            .cloned()
            .ok_or("apply_edits requires an object")?;
        if args.contains_key("tx_id") {
            return Err("apply_edits opens its own transaction; omit tx_id".into());
        }
        let mut ref_name = args.remove("ref").unwrap_or_else(|| json!("main"));
        if ref_name.is_null() {
            ref_name = json!("main");
        }
        args.insert("ref_name".into(), ref_name);
        args.entry("keep_tx_on_error").or_insert(Value::Bool(false));
        let parsed: Self =
            serde_json::from_value(Value::Object(args)).map_err(|e| e.to_string())?;
        if parsed.ops.is_empty() {
            return Err("apply_edits requires at least one op".into());
        }
        if let Some(test) = &parsed.test {
            let test = test
                .as_object()
                .ok_or("apply_edits test must be an object")?;
            if test.contains_key("tx_id")
                || test.contains_key("ref")
                || test.contains_key("record_runtime_edges")
            {
                return Err("apply_edits test targets the staged tx; omit tx_id, ref and record_runtime_edges".into());
            }
        }
        Ok(parsed)
    }

    pub fn begin_params(&self) -> Value {
        json!({
            "ref": self.ref_name,
            "base_commit": self.base_commit,
            "agent_id": self.agent_id,
        })
    }

    pub fn stage_params(&self, tx_id: u64) -> Value {
        json!({ "tx_id": tx_id, "ref": self.ref_name, "ops": self.ops })
    }

    pub fn test_params(&self, tx_id: u64) -> Option<Value> {
        self.test.clone().map(|mut args| {
            args["tx_id"] = json!(tx_id);
            args
        })
    }

    pub fn commit_params(&self, tx_id: u64) -> Value {
        json!({ "tx_id": tx_id, "ref": self.ref_name, "message": self.message })
    }
}

impl ApplyReadSet {
    /// Check at the final writer boundary. Compare full versions only for written symbols,
    /// and contract faces for other reads so a same-file sibling body edit can still land.
    pub fn conflict(
        &self,
        store: &dyn ObjectStore,
        tx: &TxHandle,
    ) -> Result<Option<ApplyConflict>, StoreError> {
        if self.0.is_empty() {
            return Ok(None);
        }
        let head_commit = store.get_ref(&tx.target_ref)?;
        let snapshot = store.get_commit(&head_commit)?.snapshot_id;
        let ids = self.0.keys().cloned().collect();
        let current = store.get_symbols_in_snapshot(&snapshot, &ids)?;
        let mut writes = Vec::new();
        let mut reads = Vec::new();
        for (sid, (version, contract)) in &self.0 {
            let live = current.get(sid).filter(|sv| sv.alive);
            if tx.writes.contains_key(sid) {
                if live.is_none_or(|sv| sv.version_hash != *version) {
                    writes.push(sid.clone());
                }
            } else if live.is_none_or(|sv| sv.contract.contract_hash != *contract) {
                reads.push(sid.clone());
            }
        }
        let (code, conflicts) = if writes.is_empty() {
            ("StaleRead", reads)
        } else {
            writes.extend(reads);
            ("WriteConflict", writes)
        };
        Ok((!conflicts.is_empty())
            .then(|| ApplyConflict::at_head(code, head_commit, conflicts, &current)))
    }
}

impl ApplyConflict {
    fn at_head(
        code: &'static str,
        head_commit: String,
        conflicting_symbols: Vec<SymbolId>,
        current: &BTreeMap<SymbolId, SymbolVersion>,
    ) -> Self {
        let fresh_symbols = conflicting_symbols
            .iter()
            .map(|sid| {
                current.get(sid).filter(|sv| sv.alive).map_or_else(
                    || json!({ "symbol_id": sid, "alive": false }),
                    |sv| slim_symbol_value(sv, false),
                )
            })
            .collect();
        Self {
            code,
            head_commit,
            conflicting_symbols,
            fresh_symbols,
        }
    }

    /// Return fresh values for a write conflict reported by the `CommitEngine`.
    pub fn write(
        store: &dyn ObjectStore,
        target_ref: &str,
        symbols: Vec<SymbolId>,
    ) -> Result<Self, StoreError> {
        let head_commit = store.get_ref(target_ref)?;
        let snapshot = store.get_commit(&head_commit)?.snapshot_id;
        let ids = symbols.iter().cloned().collect();
        let current = store.get_symbols_in_snapshot(&snapshot, &ids)?;
        Ok(Self::at_head(
            "WriteConflict",
            head_commit,
            symbols,
            &current,
        ))
    }

    pub fn into_result(self) -> Value {
        let error = format!("{} on symbols: {:?}", self.code, self.conflicting_symbols);
        let mut result = json!(self);
        result["error"] = json!(error);
        result["conflict"] = Value::Bool(true);
        result
    }
}

impl SessionCursor {
    pub fn new(max_warnings: usize) -> Self {
        Self {
            warnings: WarningCursor::new(max_warnings),
            observations: BTreeMap::new(),
            sgp: crate::sgp_session::SgpSessionState::default(),
        }
    }

    pub(crate) fn observe(
        &mut self,
        store: &dyn ObjectStore,
        ref_name: &str,
        snapshot: &str,
        reads: &BTreeSet<SymbolId>,
    ) -> Result<(), StoreError> {
        if !reads.is_empty() {
            let current = store.get_symbols_in_snapshot(snapshot, reads)?;
            // The containers read here are watched for public `sibling_additions` (#184).
            self.warnings
                .track_read_containers(store, ref_name, snapshot, &current);
            let recorded = self.observations.entry(ref_name.into()).or_default();
            recorded.0.extend(
                current
                    .into_values()
                    .filter(|sv| sv.alive)
                    .map(|sv| (sv.symbol_id, (sv.version_hash, sv.contract.contract_hash))),
            );
        }
        Ok(())
    }

    /// Mark the symbols a successful `commit` `result` wrote as this session's own, so they
    /// never come back to it as `sibling_additions` (#184).
    pub(crate) fn note_commit(&mut self, store: &dyn ObjectStore, result: &Value) {
        let Some(snapshot) = result.get("snapshot_id").and_then(Value::as_str) else {
            return;
        };
        let written: BTreeSet<SymbolId> = result
            .get("written_symbols")
            .and_then(Value::as_array)
            .map(|ids| {
                ids.iter()
                    .filter_map(Value::as_str)
                    .map(ToString::to_string)
                    .collect()
            })
            .unwrap_or_default();
        self.note_own_writes(store, snapshot, &written);
    }

    /// Mark `written` (this session's own commit at `snapshot_id`) as known, so those symbols
    /// never come back to it as `sibling_additions`. Hosts that commit outside
    /// [`crate::McpServer::handle`] (e.g. `sace-server`'s two-phase commit) call this directly.
    pub fn note_own_writes(
        &mut self,
        store: &dyn ObjectStore,
        snapshot_id: &str,
        written: &BTreeSet<SymbolId>,
    ) {
        self.warnings.note_own_writes(store, snapshot_id, written);
    }

    /// Keep at most `MAX_SIBLING_ADDITIONS` on a reply that merged several per-step deliveries
    /// (`stage_batch`, `apply_edits`); the rest are unreported and follow on a later call.
    pub(crate) fn cap_sibling_additions(&mut self, delivery: &mut WarningDelivery) {
        let cap = sace_engine::warnings::MAX_SIBLING_ADDITIONS;
        if delivery.sibling_additions.len() > cap {
            let overflow = delivery.sibling_additions.split_off(cap);
            self.warnings.unreport_sibling_additions(&overflow);
        }
        if delivery.branch_additions.len() > cap {
            let overflow = delivery.branch_additions.split_off(cap);
            self.warnings.unreport_branch_additions(overflow);
        }
    }

    pub fn read_set(&self, args: &ApplyEditArgs) -> ApplyReadSet {
        if args.base_commit.is_some() {
            return ApplyReadSet::default();
        }
        self.observations
            .get(&args.ref_name)
            .cloned()
            .unwrap_or_default()
    }

    pub(crate) fn on_tool_call_store_for_ref(
        &mut self,
        store: &dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        ref_name: &str,
        snapshot: &str,
        reads: &BTreeSet<SymbolId>,
    ) -> WarningDelivery {
        self.warnings
            .on_tool_call_store_for_ref(store, adapter, Some(ref_name), snapshot, reads)
    }

    /// Fold a detached read's observations (and the containers it read) into this session.
    pub fn merge_observations(&mut self, other: Self) {
        self.warnings.merge_sibling_tracking(&other.warnings);
        for (ref_name, reads) in other.observations {
            self.observations
                .entry(ref_name)
                .or_default()
                .0
                .extend(reads.0);
        }
    }
}

impl McpServer {
    pub(crate) fn apply_edits_schema() -> Value {
        json!({
            "name": "apply_edits",
            "description": "Stage, optionally test, and commit edits together. Guards concurrent edits with base_commit or session reads. Aborts on error unless keep_tx_on_error is true.",
            "inputSchema": {
                "type": "object",
                "required": ["ops"],
                "properties": {
                    "ops": Self::stage_batch_tool_schema()["inputSchema"]["properties"]["ops"],
                    "ref": { "type": "string", "description": "Target branch (default main)" },
                    "base_commit": { "type": "string", "description": "Observed ancestor commit" },
                    "message": { "type": "string" },
                    "test": {
                        "type": "object",
                        "description": "run_tests args for staged edits",
                        "required": ["command"],
                        "properties": {
                            "command": { "type": "string" },
                            "args": { "type": "array", "items": { "type": "string" } },
                            "projection": { "type": "string", "enum": ["auto", "delta", "full"] },
                            "timeout_ms": { "type": "integer" },
                            "max_output_bytes": { "type": "integer" },
                            "impacted_only": { "type": "boolean" }
                        }
                    },
                    "keep_tx_on_error": { "type": "boolean", "default": false }
                }
            }
        })
    }

    /// Open a tx from an observed ancestor using the same pinning and ID allocation used to
    /// hydrate durable txs. The `CommitEngine` compares every staged write to this base.
    pub(crate) fn begin_from_commit(
        &mut self,
        store: &mut dyn ObjectStore,
        author: &str,
        target_ref: &str,
        base_commit: &str,
    ) -> Result<u64, String> {
        let head = store.get_ref(target_ref).map_err(|e| e.to_string())?;
        let base = store.get_commit(base_commit).map_err(|e| e.to_string())?;
        if head != base.commit_id
            && !store
                .ancestors(&head)
                .map_err(|e| e.to_string())?
                .contains(&base.commit_id)
        {
            return Err(format!(
                "base_commit {base_commit} is not an ancestor of {target_ref}"
            ));
        }
        let mut tx_id = self.commit_engine.next_tx_id();
        while self.commit_engine.active_tx(tx_id).is_some() {
            tx_id = tx_id.checked_add(1).ok_or("transaction ids exhausted")?;
        }
        self.hydrate_tx(
            store,
            TxHandle {
                tx_id,
                agent_id: author.into(),
                target_ref: target_ref.into(),
                base_commit: base.commit_id,
                base_snapshot_id: base.snapshot_id,
                writes: BTreeMap::new(),
                order_touched: BTreeSet::new(),
                contract_overrides: BTreeMap::new(),
                container_writes: BTreeMap::new(),
                deleted_containers: BTreeSet::new(),
                container_bases: BTreeMap::new(),
                unresolved_ratchet: self.commit_engine.unresolved_ratchet(),
            },
        )
    }

    pub(crate) fn apply_edits(
        &mut self,
        store: &mut dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        req: &ToolRequest,
    ) -> ToolResponse {
        let args = match ApplyEditArgs::parse(&req.params) {
            Ok(args) => args,
            Err(error) => return apply_error(error),
        };
        let read_set = self.session_cursor(&req.session_id).read_set(&args);
        let mut step = |tool: &str, params: Value| {
            self.handle(
                store,
                adapter,
                &ToolRequest {
                    session_id: req.session_id.clone(),
                    tool: tool.into(),
                    params,
                },
            )
        };
        let started = step("begin_tx", args.begin_params());
        if !started.ok {
            return started;
        }
        let Some(tx_id) = started.result["tx_id"].as_u64() else {
            return apply_error("begin_tx returned no transaction ID");
        };
        let mut staged = step("stage_batch", args.stage_params(tx_id));
        if !staged.ok {
            return self.apply_failure(store, tx_id, args.keep_tx_on_error, staged);
        }

        let test = args
            .test_params(tx_id)
            .map(|params| step("run_tests", params));
        if let Some(report) = &test
            && (!report.ok || report.result["passed"].as_bool() != Some(true))
        {
            staged.ok = false;
            staged.result = json!({ "error": "inline test failed", "test": report.result });
            return self.apply_failure(store, tx_id, args.keep_tx_on_error, staged);
        }
        let guard = self
            .commit_engine
            .active_tx(tx_id)
            .ok_or_else(|| "apply_edits transaction closed before commit".into())
            .and_then(|tx| read_set.conflict(store, tx).map_err(|e| e.to_string()));
        match guard {
            Ok(None) => {}
            Ok(Some(conflict)) => {
                staged.ok = false;
                staged.result = conflict.into_result();
                return self.apply_failure(store, tx_id, args.keep_tx_on_error, staged);
            }
            Err(error) => {
                return self.apply_failure(store, tx_id, args.keep_tx_on_error, apply_error(error));
            }
        }
        let mut committed = self.handle(
            store,
            adapter,
            &ToolRequest {
                session_id: req.session_id.clone(),
                tool: "commit".into(),
                params: args.commit_params(tx_id),
            },
        );
        let mut retries = 0usize;
        for _ in 0..3 {
            if committed.ok || !crate::sgp::clean_base_drift(&committed.result) {
                break;
            }
            let rebased = self.handle(
                store,
                adapter,
                &ToolRequest {
                    session_id: req.session_id.clone(),
                    tool: "rebase_tx".into(),
                    params: json!({ "tx_id": tx_id }),
                },
            );
            crate::stage_batch::merge_warnings(&mut committed.warnings, rebased.warnings);
            if !rebased.ok || crate::sgp::has_conflicts(&rebased.result) {
                committed = ToolResponse {
                    ok: false,
                    warnings: committed.warnings,
                    result: rebased.result,
                };
                break;
            }
            let recheck = self
                .commit_engine
                .active_tx(tx_id)
                .ok_or_else(|| "apply_edits transaction closed during auto-rebase".to_string())
                .and_then(|tx| read_set.conflict(store, tx).map_err(|e| e.to_string()));
            match recheck {
                Ok(None) => {}
                Ok(Some(conflict)) => {
                    committed.ok = false;
                    committed.result = conflict.into_result();
                    break;
                }
                Err(error) => {
                    committed.ok = false;
                    committed.result = json!({ "error": error });
                    break;
                }
            }
            retries += 1;
            let prior_warnings = std::mem::take(&mut committed.warnings);
            committed = self.handle(
                store,
                adapter,
                &ToolRequest {
                    session_id: req.session_id.clone(),
                    tool: "commit".into(),
                    params: args.commit_params(tx_id),
                },
            );
            crate::stage_batch::merge_warnings(&mut committed.warnings, prior_warnings);
        }
        crate::stage_batch::merge_warnings(&mut committed.warnings, started.warnings);
        crate::stage_batch::merge_warnings(&mut committed.warnings, staged.warnings);
        if let Some(report) = test {
            crate::stage_batch::merge_warnings(&mut committed.warnings, report.warnings);
            committed.result["test"] = report.result;
        }
        self.session_cursor(&req.session_id)
            .cap_sibling_additions(&mut committed.warnings);
        if committed.ok {
            committed.result["op_count"] = staged.result["op_count"].clone();
            committed.result["advisory_diagnostics"] =
                staged.result["advisory_diagnostics"].clone();
            if retries > 0 {
                committed.result["auto_rebased"] = Value::Bool(true);
                committed.result["auto_rebase_retries"] = json!(retries);
            }
            committed
        } else {
            self.apply_failure(store, tx_id, args.keep_tx_on_error, committed)
        }
    }

    fn apply_failure(
        &mut self,
        store: &mut dyn ObjectStore,
        tx_id: u64,
        keep: bool,
        mut failure: ToolResponse,
    ) -> ToolResponse {
        if !keep
            && self.commit_engine.active_tx(tx_id).is_some()
            && let Err(error) = self.commit_engine.abort(store, tx_id)
        {
            failure.result["cleanup_error"] = json!(error.to_string());
        }
        let alive = self.commit_engine.active_tx(tx_id).is_some();
        failure.result["tx_alive"] = json!(alive);
        if let Some(fields) = failure.result.as_object_mut() {
            if alive {
                fields.insert("tx_id".into(), json!(tx_id));
            } else {
                fields.remove("tx_id");
            }
        }
        failure
    }
}

#[cfg(test)]
mod sibling_additions_tests {
    //! Issue #184: passive, container-scoped, signature-only `sibling_additions` ride the
    //! stale-contract warning channel of every tool call, and cost nothing when empty.

    use crate::{McpServer, ToolRequest, ToolResponse};
    use sace_engine::warnings::SIBLING_ADDITIONS_NOTE;
    use sace_engine::{CompatClass, LanguageAdapter, MemoryStore, SoundnessMode};
    use sace_model::{
        Container, ContainerId, Contract, Diagnostic, ProjectedContainer, Snapshot, SymbolId,
        SymbolVersion,
    };
    use serde_json::{Value, json};
    use std::collections::{BTreeMap, BTreeSet};

    /// Accept-everything adapter: warning delivery, not validation, is under test.
    #[derive(Debug)]
    struct OpenAdapter;

    impl LanguageAdapter for OpenAdapter {
        fn language(&self) -> &'static str {
            "mock"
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
                CompatClass::Compatible
            }
        }
        fn impacted(&self, _snapshot: &Snapshot, _target: &SymbolId) -> BTreeSet<SymbolId> {
            BTreeSet::new()
        }
        fn validate_scoped(
            &self,
            _snapshot: &Snapshot,
            _to_check: &BTreeSet<SymbolId>,
        ) -> Result<(), Vec<Diagnostic>> {
            Ok(())
        }
        fn project_container(
            &self,
            _snapshot: &Snapshot,
            _container_id: &ContainerId,
        ) -> Result<ProjectedContainer, String> {
            Err("projection not needed".into())
        }
        /// The mock language calls its exported symbols public.
        fn is_public(&self, symbol: &SymbolVersion) -> bool {
            sace_engine::visibility_is_one_of(&symbol.visibility, &["exported"])
        }
    }

    fn symbol(id: &str, container: &str, name: &str, order_rank: u64) -> SymbolVersion {
        let mut sv = SymbolVersion {
            symbol_id: id.into(),
            alive: true,
            language: "mock".into(),
            kind: "function".into(),
            display_name: name.into(),
            namespace: "value".into(),
            container_id: container.into(),
            parent_id: None,
            visibility: "exported".into(),
            body: format!("fn {name}() {{}}"),
            doc: String::new(),
            contract: Contract::new("mock", format!("fn {name}()")),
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

    fn container(id: &str, path: &str, members: &[&str]) -> Container {
        let mut ctr = Container::new(id, "mock", "module", path, false);
        ctr.members = members.iter().map(|m| (*m).to_string()).collect();
        ctr.rehash();
        ctr
    }

    /// `main` holds `ctr_demo` (`sym_a`, `sym_b`) and `ctr_other` (`sym_o`).
    fn harness() -> (McpServer, MemoryStore) {
        let snap = Snapshot::from_maps(
            BTreeMap::from([
                ("sym_a".into(), symbol("sym_a", "ctr_demo", "a", 0)),
                ("sym_b".into(), symbol("sym_b", "ctr_demo", "b", 1)),
                ("sym_o".into(), symbol("sym_o", "ctr_other", "o", 0)),
            ]),
            BTreeMap::from([
                (
                    "ctr_demo".into(),
                    container("ctr_demo", "src/demo.mock", &["sym_a", "sym_b"]),
                ),
                (
                    "ctr_other".into(),
                    container("ctr_other", "src/other.mock", &["sym_o"]),
                ),
            ]),
        );
        let (store, _root) = MemoryStore::init_with_root(snap, "main");
        (McpServer::new(2, 10), store)
    }

    fn call(
        server: &mut McpServer,
        store: &mut MemoryStore,
        session: &str,
        tool: &str,
        params: Value,
    ) -> ToolResponse {
        let req = ToolRequest {
            session_id: session.into(),
            tool: tool.into(),
            params,
        };
        let resp = server.handle(store, &OpenAdapter, &req);
        assert!(resp.ok, "{tool}: {}", resp.result);
        resp
    }

    /// `session` stages `ops` in its own tx on `ref_name`, then commits them.
    fn land(
        server: &mut McpServer,
        store: &mut MemoryStore,
        session: &str,
        ref_name: &str,
        ops: &Value,
    ) {
        let begin = call(
            server,
            store,
            session,
            "begin_tx",
            json!({ "ref": ref_name }),
        );
        let tx = begin.result["tx_id"].as_u64().expect("tx_id");
        call(
            server,
            store,
            session,
            "stage_batch",
            json!({ "tx_id": tx, "ops": ops }),
        );
        call(server, store, session, "commit", json!({ "tx_id": tx }));
    }

    /// A `create_symbol` op whose body holds a marker that must never reach the reply.
    fn create(container: &str, id: &str, name: &str, visibility: &str) -> Value {
        json!({
            "op": "create_symbol",
            "container_id": container,
            "symbol_id": id,
            "display_name": name,
            "kind": "function",
            "visibility": visibility,
            "contract_surface": format!("fn {name}()"),
            "body": format!("fn {name}() {{ let body_marker = 1; }}"),
        })
    }

    /// Session `me` reads the outline of `ctr_demo`.
    fn read_demo(server: &mut McpServer, store: &mut MemoryStore) {
        let params = json!({ "container_id": "ctr_demo" });
        call(server, store, "me", "read_container", params);
    }

    fn sibling_ids(resp: &ToolResponse) -> Vec<&str> {
        resp.warnings
            .sibling_additions
            .iter()
            .map(|addition| addition.symbol_id.as_str())
            .collect()
    }

    #[test]
    fn clean_replies_carry_no_sibling_additions() {
        let (mut server, mut store) = harness();
        read_demo(&mut server, &mut store);
        let again = call(
            &mut server,
            &mut store,
            "me",
            "read_symbol",
            json!({ "symbol_id": "sym_a" }),
        );
        assert!(again.warnings.is_empty(), "{:?}", again.warnings);
        let wire = serde_json::to_value(&again).expect("json");
        assert!(wire.get("warnings").is_none(), "zero extra tokens: {wire}");
    }

    #[test]
    fn a_teammate_public_addition_piggybacks_once_signature_only() {
        let (mut server, mut store) = harness();
        read_demo(&mut server, &mut store);
        let ops = json!([
            create("ctr_demo", "sym_new", "fresh", "exported"),
            create("ctr_demo", "sym_hidden", "hidden", "private"),
            create("ctr_other", "sym_far", "far", "exported"),
        ]);
        land(&mut server, &mut store, "mate", "main", &ops);

        let told = call(&mut server, &mut store, "me", "head", json!({}));
        assert_eq!(sibling_ids(&told), vec!["sym_new"], "{:?}", told.warnings);
        let addition = &told.warnings.sibling_additions[0];
        assert_eq!(addition.signature, "fn fresh()");
        assert_eq!(addition.path, "src/demo.mock");
        assert_eq!(addition.container_id, "ctr_demo");
        assert_eq!(told.warnings.note.as_deref(), Some(SIBLING_ADDITIONS_NOTE));
        let wire = serde_json::to_value(&told).expect("json");
        let entry = &wire["warnings"]["sibling_additions"][0];
        assert_eq!(entry["symbol_id"], json!("sym_new"), "{wire}");
        assert!(entry.get("body").is_none(), "{wire}");
        assert!(!wire.to_string().contains("body_marker"), "{wire}");

        let quiet = call(&mut server, &mut store, "me", "head", json!({}));
        assert!(
            quiet.warnings.is_empty(),
            "delivered once: {:?}",
            quiet.warnings
        );
        assert!(quiet.warnings.note.is_none());
    }

    #[test]
    fn the_session_s_own_commits_are_not_reported_back() {
        let (mut server, mut store) = harness();
        read_demo(&mut server, &mut store);
        let begin = call(&mut server, &mut store, "me", "begin_tx", json!({}));
        let tx = begin.result["tx_id"].as_u64().expect("tx_id");
        let ops = json!([create("ctr_demo", "sym_mine", "mine", "exported")]);
        let batch = json!({ "tx_id": tx, "ops": ops });
        call(&mut server, &mut store, "me", "stage_batch", batch);
        // The commit reply itself is the first call to see the new HEAD.
        let params = json!({ "tx_id": tx });
        let commit = call(&mut server, &mut store, "me", "commit", params);
        assert!(
            commit.warnings.sibling_additions.is_empty(),
            "{:?}",
            commit.warnings
        );
        let next = call(&mut server, &mut store, "me", "head", json!({}));
        assert!(
            next.warnings.sibling_additions.is_empty(),
            "{:?}",
            next.warnings
        );
    }

    #[test]
    fn tx_scoped_reads_watch_the_branch_the_tx_targets() {
        let (mut server, mut store) = harness();
        let branch = json!({ "name": "feat", "from_ref": "main" });
        call(&mut server, &mut store, "me", "create_branch", branch);
        let params = json!({ "ref": "feat" });
        let begin = call(&mut server, &mut store, "me", "begin_tx", params);
        let tx = begin.result["tx_id"].as_u64().expect("tx_id");
        let read = json!({ "symbol_id": "sym_a", "tx_id": tx });
        call(&mut server, &mut store, "me", "read_symbol", read);

        // Landing on `main` leaves `feat` untouched: nothing to report.
        let ops = json!([create("ctr_demo", "sym_main_only", "main_only", "exported")]);
        land(&mut server, &mut store, "mate", "main", &ops);
        let read = json!({ "symbol_id": "sym_b", "tx_id": tx });
        let quiet = call(&mut server, &mut store, "me", "read_symbol", read);
        assert!(
            quiet.warnings.sibling_additions.is_empty(),
            "{:?}",
            quiet.warnings
        );

        // A teammate landing on `feat` is reported on the next tx-scoped call.
        let ops = json!([create("ctr_demo", "sym_feat", "on_feat", "exported")]);
        land(&mut server, &mut store, "mate", "feat", &ops);
        let read = json!({ "symbol_id": "sym_b", "tx_id": tx });
        let told = call(&mut server, &mut store, "me", "read_symbol", read);
        assert_eq!(sibling_ids(&told), vec!["sym_feat"], "{:?}", told.warnings);
    }
}
