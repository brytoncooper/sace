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

    pub fn read_set(&self, args: &ApplyEditArgs) -> ApplyReadSet {
        if args.base_commit.is_some() {
            return ApplyReadSet::default();
        }
        self.observations
            .get(&args.ref_name)
            .cloned()
            .unwrap_or_default()
    }

    pub(crate) fn on_tool_call_store(
        &mut self,
        store: &dyn ObjectStore,
        snapshot: &str,
        reads: &BTreeSet<SymbolId>,
    ) -> WarningDelivery {
        self.warnings.on_tool_call_store(store, snapshot, reads)
    }

    pub fn merge_observations(&mut self, other: Self) {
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
        crate::stage_batch::merge_warnings(&mut committed.warnings, started.warnings);
        crate::stage_batch::merge_warnings(&mut committed.warnings, staged.warnings);
        if let Some(report) = test {
            crate::stage_batch::merge_warnings(&mut committed.warnings, report.warnings);
            committed.result["test"] = report.result;
        }
        if committed.ok {
            committed.result["op_count"] = staged.result["op_count"].clone();
            committed.result["advisory_diagnostics"] =
                staged.result["advisory_diagnostics"].clone();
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
