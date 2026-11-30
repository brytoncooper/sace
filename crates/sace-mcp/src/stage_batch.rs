//! `stage_batch` (issue #40): several staging ops in ONE all-or-nothing tool call, plus the soft
//! transaction-size advisory that every staging tool attaches once a tx grows large.

use crate::{McpServer, ToolRequest, ToolResponse};
use sace_engine::{LanguageAdapter, ObjectStore, WarningDelivery};
use serde_json::{Value, json};
use std::collections::BTreeSet;

/// Default `--tx-warn-threshold`: the number of staged items (symbol writes plus container
/// creates / edits / deletes) at which every staging call starts attaching the soft tx-size
/// advisory to `result.warnings`. `0` disables the advisory.
pub const DEFAULT_TX_WARN_THRESHOLD: usize = 20;

/// Tools that stage into an open tx, and so carry the soft tx-size advisory.
pub const STAGING_TOOLS: [&str; 10] = [
    "write_symbol",
    "replace_in_symbol",
    "rename_symbol",
    "move_symbol",
    "create_symbol",
    "delete_symbol",
    "create_container",
    "delete_container",
    "update_container_imports",
    "stage_batch",
];

/// Op kinds `stage_batch` accepts. Each op takes exactly the arguments of the tool of that name,
/// minus `tx_id` (every op stages into the batch's own tx).
pub const STAGE_BATCH_OPS: [&str; 6] = [
    "write_symbol",
    "replace_in_symbol",
    "create_symbol",
    "delete_symbol",
    "create_container",
    "update_container_imports",
];

impl McpServer {
    /// Set the soft tx-size advisory threshold (`--tx-warn-threshold`; `0` disables it).
    #[must_use]
    pub fn with_tx_warn_threshold(mut self, threshold: usize) -> Self {
        self.tx_warn_threshold = threshold;
        self
    }

    /// The soft tx-size advisory threshold (`0` = disabled).
    #[must_use]
    pub fn tx_warn_threshold(&self) -> usize {
        self.tx_warn_threshold
    }

    /// The advisory for open tx `tx_id` once it holds at least `tx_warn_threshold` staged items.
    pub(crate) fn tx_size_advisory(&self, tx_id: u64) -> Option<String> {
        let threshold = self.tx_warn_threshold;
        let staged = self.commit_engine.active_tx(tx_id)?.staged_len();
        (threshold > 0 && staged >= threshold).then(|| {
            format!(
                "tx {tx_id} has {staged} staged items (advisory threshold {threshold}): commit a \
                 small compiling slice now, or move the remaining work to its own branch with \
                 `create_branch`, to reduce rebase and conflict risk. Advisory only: commit is \
                 not blocked"
            )
        })
    }

    /// Append the soft tx-size advisory of a staging tool's tx to its `result.warnings` array.
    /// Non-blocking: `ok` and every other result field stay exactly as the tool returned them.
    pub(crate) fn attach_tx_size_advisory(&self, tool: &str, params: &Value, result: &mut Value) {
        if !STAGING_TOOLS.contains(&tool) {
            return;
        }
        let Some(advisory) = params
            .get("tx_id")
            .and_then(Value::as_u64)
            .and_then(|tx_id| self.tx_size_advisory(tx_id))
        else {
            return;
        };
        if let Value::Object(obj) = result {
            if let Some(Value::Array(list)) = obj.get_mut("warnings") {
                list.push(Value::String(advisory));
            } else {
                obj.insert("warnings".to_string(), json!([advisory]));
            }
        }
    }

    /// `stage_batch` schema for `tools/list`.
    pub(crate) fn stage_batch_tool_schema() -> Value {
        json!({
            "name": "stage_batch",
            "description": "Stage several ops into ONE open tx in a single all-or-nothing call. Each op is {\"op\": write_symbol | replace_in_symbol | create_symbol | delete_symbol | create_container | update_container_imports, ...that tool's own arguments without tx_id}, applied in order. If op #k fails, ops #0..#k-1 are rolled back so the tx is exactly as before the call (tx_alive: true), and the error carries op_index. Returns slim per-op receipts plus the combined advisory_diagnostics",
            "inputSchema": {
                "type": "object",
                "required": ["tx_id", "ops"],
                "properties": {
                    "tx_id": { "type": "integer" },
                    "ops": {
                        "type": "array",
                        "description": "Ops applied in order; each carries `op` plus that tool's arguments (no tx_id)",
                        "items": {
                            "type": "object",
                            "required": ["op"],
                            "properties": { "op": { "type": "string", "enum": STAGE_BATCH_OPS } }
                        }
                    }
                }
            }
        })
    }

    /// `stage_batch`: every op runs through the ordinary per-tool path against one checkpoint
    /// of the tx, which is restored on the first failure (all-or-nothing). Stale-contract
    /// warnings the per-op calls deliver are merged into this reply's `warnings`.
    pub(crate) fn stage_batch(
        &mut self,
        store: &mut dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        req: &ToolRequest,
    ) -> ToolResponse {
        let mut warnings = WarningDelivery::default();
        let (ok, mut result) = match self.stage_batch_ops(store, adapter, req, &mut warnings) {
            Ok(result) => (true, result),
            Err(result) => (false, result),
        };
        self.attach_tx_size_advisory("stage_batch", &req.params, &mut result);
        let ref_name = req
            .params
            .get("ref")
            .and_then(Value::as_str)
            .unwrap_or("main");
        if let Ok(snap_id) = Self::head_snapshot_id(store, ref_name) {
            let tail = self.session_cursor(&req.session_id).on_tool_call_store(
                store,
                &snap_id,
                &BTreeSet::new(),
            );
            merge_warnings(&mut warnings, tail);
        }
        ToolResponse {
            ok,
            warnings,
            result,
        }
    }

    /// Validate every op, then stage them in order; `Err` is the complete error `result`.
    fn stage_batch_ops(
        &mut self,
        store: &mut dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        req: &ToolRequest,
        warnings: &mut WarningDelivery,
    ) -> Result<Value, Value> {
        let Some(tx_id) = req.params.get("tx_id").and_then(Value::as_u64) else {
            return Err(json!({ "error": "stage_batch: `tx_id` (integer) is required" }));
        };
        let Some(Value::Array(ops)) = req.params.get("ops") else {
            return Err(json!({
                "error": "stage_batch: `ops` must be an array of {\"op\": ..., ...} objects",
                "tx_alive": self.commit_engine.active_tx(tx_id).is_some(),
            }));
        };
        // Nothing is staged unless EVERY op is well-formed.
        let mut calls = Vec::with_capacity(ops.len());
        for (op_index, op) in ops.iter().enumerate() {
            match Self::batch_op_request(req, tx_id, op) {
                Ok(call) => calls.push(call),
                Err(msg) => {
                    return Err(json!({
                        "error": format!("stage_batch op #{op_index} is invalid: {msg}; nothing was staged"),
                        "op_index": op_index,
                        "rolled_back_ops": 0,
                        "tx_alive": self.commit_engine.active_tx(tx_id).is_some(),
                    }));
                }
            }
        }
        let checkpoint = self
            .commit_engine
            .checkpoint_tx(tx_id)
            .map_err(|e| json!({ "error": e.to_string(), "tx_alive": false }))?;
        let mut results = Vec::with_capacity(calls.len());
        let mut diagnostics: Vec<Value> = Vec::new();
        for (op_index, call) in calls.iter().enumerate() {
            let resp = self.handle(store, adapter, call);
            merge_warnings(warnings, resp.warnings);
            let mut op_result = resp.result;
            // The batch reports the tx-size advisory once, for the whole batch.
            if let Value::Object(obj) = &mut op_result {
                obj.remove("warnings");
            }
            if !resp.ok {
                let restored = self.commit_engine.restore_tx(checkpoint).is_ok();
                let msg = op_result
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("op failed")
                    .to_string();
                return Err(json!({
                    "error": format!(
                        "stage_batch op #{op_index} ({}) failed: {msg}; rolled back the {op_index} earlier op(s), the tx is exactly as before this call",
                        call.tool
                    ),
                    "op_index": op_index,
                    "op": call.tool,
                    "op_error": op_result,
                    "rolled_back_ops": op_index,
                    "tx_alive": restored && self.commit_engine.active_tx(tx_id).is_some(),
                }));
            }
            if let Some(Value::Array(diags)) = op_result.get("advisory_diagnostics") {
                diagnostics.extend(diags.iter().cloned());
            }
            let mut slim = serde_json::Map::new();
            slim.insert("staged".into(), json!(true));
            for key in ["symbol_id", "container_id", "display_name", "path"] {
                if let Some(v) = op_result.get(key) {
                    slim.insert(key.into(), v.clone());
                } else if let Some(v) = op_result.get("symbol").and_then(|s| s.get(key)) {
                    slim.insert(key.into(), v.clone());
                }
            }
            results.push(
                json!({ "op_index": op_index, "op": call.tool, "result": Value::Object(slim) }),
            );
        }
        Ok(json!({
            "staged": true,
            "tx_id": tx_id,
            "op_count": results.len(),
            "results": results,
            "advisory_diagnostics": diagnostics,
        }))
    }

    /// The per-tool request for one batch op: its own arguments plus the batch's `tx_id`.
    fn batch_op_request(req: &ToolRequest, tx_id: u64, op: &Value) -> Result<ToolRequest, String> {
        let Value::Object(fields) = op else {
            return Err("each op must be an object".to_string());
        };
        let tool = fields
            .get("op")
            .and_then(Value::as_str)
            .ok_or("missing string field `op`")?;
        if !STAGE_BATCH_OPS.contains(&tool) {
            return Err(format!(
                "unsupported op `{tool}` (expected one of: {})",
                STAGE_BATCH_OPS.join(", ")
            ));
        }
        if let Some(own) = fields.get("tx_id")
            && own.as_u64() != Some(tx_id)
        {
            return Err(format!(
                "op tx_id {own} differs from the batch tx_id {tx_id}; omit tx_id inside ops"
            ));
        }
        let mut params = fields.clone();
        params.remove("op");
        params.insert("tx_id".to_string(), json!(tx_id));
        Ok(ToolRequest {
            session_id: req.session_id.clone(),
            tool: tool.to_string(),
            params: Value::Object(params),
        })
    }
}

/// Fold the stale-contract warnings one per-op call delivered into the batch's reply.
fn merge_warnings(into: &mut WarningDelivery, more: WarningDelivery) {
    for item in more.shown {
        if !into.shown.contains(&item) {
            into.shown.push(item);
        }
    }
    into.overflow_count = into.overflow_count.max(more.overflow_count);
}
