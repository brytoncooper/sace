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
pub const STAGE_BATCH_OPS: [&str; 9] = [
    "write_symbol",
    "replace_in_symbol",
    "create_symbol",
    "delete_symbol",
    "create_container",
    "update_container_imports",
    "rename_symbol",
    "move_symbol",
    "delete_container",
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
            "description": "Stage several ops into ONE open tx, in order, all-or-nothing. Each op has an `op` from the schema and that tool's arguments minus tx_id. If op #k fails, ops 0..k-1 roll back (tx unchanged, tx_alive: true; error has op_index). Returns per-op receipts + advisory_diagnostics",
            "inputSchema": {
                "type": "object",
                "required": ["tx_id", "ops"],
                "properties": {
                    "tx_id": { "type": "integer" },
                    "ops": {
                        "type": "array",
                        "description": "Each: `op` + that tool's arguments (no tx_id)",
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
            let tail = self
                .session_cursor(&req.session_id)
                .on_tool_call_store_for_ref(store, ref_name, &snap_id, &BTreeSet::new());
            merge_warnings(&mut warnings, tail);
        }
        self.session_cursor(&req.session_id)
            .cap_sibling_additions(&mut warnings);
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

/// Fold the stale-contract warnings (and sibling / branch additions) one per-op call delivered into
/// the batch's reply.
pub(crate) fn merge_warnings(into: &mut WarningDelivery, more: WarningDelivery) {
    for item in more.shown {
        if !into.shown.contains(&item) {
            into.shown.push(item);
        }
    }
    into.overflow_count = into.overflow_count.max(more.overflow_count);
    into.add_sibling_additions(more.sibling_additions);
    into.add_branch_additions(more.branch_additions);
    if let Some(reused) = more.sibling_additions_reused {
        let total = into
            .sibling_additions_reused
            .unwrap_or(0)
            .saturating_add(reused);
        if total > 0 {
            into.sibling_additions_reused = Some(total);
        }
    }
    for item in more.in_flight_overlap {
        if into.in_flight_overlap.len() >= 5 {
            break;
        }
        if !into.in_flight_overlap.contains(&item) {
            into.in_flight_overlap.push(item);
        }
    }
}

#[cfg(test)]
mod escape_fidelity_tests {
    //! Issue #66 regression guards: symbol bodies carrying escape sequences round-trip
    //! byte-for-byte through every staging tool, `stage_batch`, the JSON-RPC wire and the reads.
    //!
    //! `sace-mcp` never unescapes a body: tool arguments are decoded exactly once, by `serde_json`
    //! at the JSON-RPC boundary, and stored verbatim. The decoding reported in #66 happens in the
    //! agent's tool-argument layer before the request is serialized; a correctly escaped wire
    //! string is preserved (`json_rpc_wire_round_trip_is_byte_exact`).
    //!
    //! Fixtures are assembled from [`BS`] instead of being typed as backslash escapes in this
    //! source, so a decoder in the authoring channel cannot silently turn them into the characters
    //! they denote (which would make every assertion vacuous);
    //! `fixtures_are_ascii_escapes_not_decoded_chars` pins their exact bytes.

    use crate::{McpServer, ToolRequest, ToolResponse};
    use sace_engine::{CompatClass, LanguageAdapter, MemoryStore, SoundnessMode};
    use sace_model::{
        Container, ContainerId, Contract, Diagnostic, ProjectedContainer, Snapshot, SymbolId,
        SymbolVersion,
    };
    use serde_json::{Value, json};
    use std::collections::{BTreeMap, BTreeSet};

    /// One ASCII backslash (`0x5c`).
    const BS: char = '\\';
    /// U+00E9, what a lone backslash-u-`00e9` escape decodes to.
    const E_ACUTE: char = '\u{e9}';

    /// The 6 ASCII bytes backslash, `u`, `0`, `0`, `e`, `9`.
    fn u4() -> String {
        format!("{BS}u00e9")
    }

    /// `(label, exact text)` of every escape form #66 names, plus real CR LF and U+00E9.
    fn escape_forms() -> Vec<(&'static str, String)> {
        vec![
            ("u4", u4()),
            ("u_braced", format!("{BS}u{{00e9}}")),
            ("escaped_backslash_u4", format!("{BS}{}", u4())),
            ("surrogate_pair", format!("{BS}ud83d{BS}ude00")),
            ("hex_x1b", format!("{BS}x1b")),
            ("lf_escape", format!("{BS}n")),
            ("crlf_escape", format!("{BS}r{BS}n")),
            ("escaped_quote", format!("{BS}{}", '"')),
            ("raw_string", format!("r#{q}{}{q}#", u4(), q = '"')),
            ("real_crlf", "\r\n".to_string()),
            ("real_e_acute", E_ACUTE.to_string()),
        ]
    }

    /// Every escape form in one body; `MARK` is a unique `replace_in_symbol` target.
    fn fixture_body(name: &str) -> String {
        let forms: Vec<String> = escape_forms().into_iter().map(|(_, text)| text).collect();
        format!("fn {name}() {{ MARK; {} }}", forms.join(" | "))
    }

    /// Accept-everything adapter: byte fidelity of the tool layer, not validation, is under test.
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
    }

    fn symbol(id: &str, name: &str, order_rank: u64) -> SymbolVersion {
        let mut sv = SymbolVersion {
            symbol_id: id.into(),
            alive: true,
            language: "mock".into(),
            kind: "function".into(),
            display_name: name.into(),
            namespace: "value".into(),
            container_id: "ctr_demo".into(),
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

    /// `main` holds `ctr_demo` with `sym_a` and `sym_b`.
    fn harness() -> (McpServer, MemoryStore) {
        let mut ctr = Container::new("ctr_demo", "mock", "module", "src/demo.mock", false);
        ctr.members = vec!["sym_a".into(), "sym_b".into()];
        ctr.rehash();
        let snap = Snapshot::from_maps(
            BTreeMap::from([
                ("sym_a".into(), symbol("sym_a", "a", 0)),
                ("sym_b".into(), symbol("sym_b", "b", 1)),
            ]),
            BTreeMap::from([("ctr_demo".into(), ctr)]),
        );
        let (store, _root) = MemoryStore::init_with_root(snap, "main");
        (McpServer::new(2, 10), store)
    }

    fn call(
        server: &mut McpServer,
        store: &mut MemoryStore,
        tool: &str,
        params: Value,
    ) -> ToolResponse {
        let req = ToolRequest {
            session_id: "s".into(),
            tool: tool.into(),
            params,
        };
        server.handle(store, &OpenAdapter, &req)
    }

    fn ok(server: &mut McpServer, store: &mut MemoryStore, tool: &str, params: Value) -> Value {
        let resp = call(server, store, tool, params);
        assert!(resp.ok, "{tool}: {}", resp.result);
        resp.result
    }

    fn begin(server: &mut McpServer, store: &mut MemoryStore) -> u64 {
        ok(server, store, "begin_tx", json!({}))["tx_id"]
            .as_u64()
            .expect("tx_id")
    }

    /// The body `read_symbol` returns: from open tx `tx` (`Some`) or from `main` (`None`).
    fn body(server: &mut McpServer, store: &mut MemoryStore, sid: &str, tx: Option<u64>) -> String {
        let params = match tx {
            Some(tx_id) => json!({ "symbol_id": sid, "tx_id": tx_id }),
            None => json!({ "symbol_id": sid, "ref": "main" }),
        };
        ok(server, store, "read_symbol", params)["symbol"]["body"]
            .as_str()
            .expect("body")
            .to_string()
    }

    /// One `tools/call`, serialized to wire text and parsed back exactly like a transport does.
    fn rpc_call(
        server: &mut McpServer,
        store: &mut MemoryStore,
        tool: &str,
        arguments: &Value,
    ) -> Value {
        let request = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": tool, "arguments": arguments },
        });
        let wire = serde_json::to_string(&request).expect("encode request");
        let msg: Value = serde_json::from_str(&wire).expect("decode request");
        let reply = server
            .handle_jsonrpc(store, &OpenAdapter, "s", &msg)
            .expect("reply");
        let reply_wire = serde_json::to_string(&reply).expect("encode reply");
        let reply: Value = serde_json::from_str(&reply_wire).expect("decode reply");
        let text = reply["result"]["content"][0]["text"]
            .as_str()
            .expect("text content");
        let resp: Value = serde_json::from_str(text).expect("tool response JSON");
        assert_eq!(resp["ok"], json!(true), "{tool}: {resp}");
        resp["result"].clone()
    }

    #[test]
    fn fixtures_are_ascii_escapes_not_decoded_chars() {
        assert_eq!(u4().as_bytes(), [0x5c, 0x75, 0x30, 0x30, 0x65, 0x39]);
        assert_eq!(E_ACUTE.to_string().as_bytes(), [0xc3, 0xa9]);
        for (label, text) in escape_forms() {
            match label {
                "real_crlf" => assert_eq!(text.as_bytes(), [0x0d, 0x0a]),
                "real_e_acute" => assert_eq!(text.as_bytes(), [0xc3, 0xa9]),
                _ => {
                    assert!(text.is_ascii(), "{label}: {text:?}");
                    assert!(text.contains(BS), "{label}: {text:?}");
                }
            }
        }
    }

    #[test]
    fn write_symbol_and_create_symbol_round_trip_every_escape_form() {
        let (mut server, mut store) = harness();
        let tx = begin(&mut server, &mut store);
        for (label, text) in escape_forms() {
            let src = format!("fn a() {{ let _ = {text}; }}");
            let params = json!({ "tx_id": tx, "symbol_id": "sym_a", "body": src });
            ok(&mut server, &mut store, "write_symbol", params);
            let staged = body(&mut server, &mut store, "sym_a", Some(tx));
            assert_eq!(staged, src, "write_symbol {label}");
        }
        let all = fixture_body("fresh");
        let create = json!({
            "tx_id": tx,
            "container_id": "ctr_demo",
            "symbol_id": "sym_new",
            "display_name": "fresh",
            "kind": "function",
            "body": all,
        });
        ok(&mut server, &mut store, "create_symbol", create);
        assert_eq!(body(&mut server, &mut store, "sym_new", Some(tx)), all);
        let last = fixture_body("a");
        let write = json!({ "tx_id": tx, "symbol_id": "sym_a", "body": last });
        ok(&mut server, &mut store, "write_symbol", write);
        let commit = json!({ "tx_id": tx, "message": "issue 66 escapes" });
        ok(&mut server, &mut store, "commit", commit);
        assert_eq!(body(&mut server, &mut store, "sym_a", None), last);
        assert_eq!(body(&mut server, &mut store, "sym_new", None), all);
    }

    #[test]
    fn replace_in_symbol_matches_and_inserts_escapes_literally() {
        let (mut server, mut store) = harness();
        let tx = begin(&mut server, &mut store);
        let quoted = |text: &str| format!("fn a() {{ let s = {q}{text}{q}; }}", q = '"');
        let write = json!({ "tx_id": tx, "symbol_id": "sym_a", "body": quoted(&u4()) });
        ok(&mut server, &mut store, "write_symbol", write);

        // `old` is never normalized: the decoded character does not match the literal escape.
        let decoded = E_ACUTE.to_string();
        let params = json!({ "tx_id": tx, "symbol_id": "sym_a", "old": decoded, "new": "x" });
        let miss = call(&mut server, &mut store, "replace_in_symbol", params);
        assert!(!miss.ok, "{}", miss.result);
        assert!(
            miss.result.to_string().contains("found 0"),
            "{}",
            miss.result
        );

        // Escape forms in `old` and `new` are matched and inserted verbatim.
        let new = format!("{BS}x1b{BS}u{{00e9}}{BS}{}{BS}r{BS}n", u4());
        let params = json!({ "tx_id": tx, "symbol_id": "sym_a", "old": u4(), "new": new });
        ok(&mut server, &mut store, "replace_in_symbol", params);
        assert_eq!(
            body(&mut server, &mut store, "sym_a", Some(tx)),
            quoted(&new)
        );

        // And back: the inserted text is itself a literal `old`.
        let params = json!({ "tx_id": tx, "symbol_id": "sym_a", "old": new, "new": u4() });
        ok(&mut server, &mut store, "replace_in_symbol", params);
        assert_eq!(
            body(&mut server, &mut store, "sym_a", Some(tx)),
            quoted(&u4())
        );
        ok(&mut server, &mut store, "commit", json!({ "tx_id": tx }));
        assert_eq!(body(&mut server, &mut store, "sym_a", None), quoted(&u4()));
    }

    #[test]
    fn stage_batch_ops_preserve_every_escape_form() {
        let (mut server, mut store) = harness();
        let tx = begin(&mut server, &mut store);
        let all = fixture_body("fresh");
        let import = format!("use {}", u4());
        let ops = json!([
            { "op": "create_container", "path": "src/esc.mock", "container_id": "ctr_esc" },
            {
                "op": "create_symbol",
                "container_id": "ctr_esc",
                "symbol_id": "sym_new",
                "display_name": "fresh",
                "kind": "function",
                "body": all,
            },
            { "op": "write_symbol", "symbol_id": "sym_a", "body": fixture_body("a") },
            { "op": "replace_in_symbol", "symbol_id": "sym_a", "old": "MARK", "new": u4() },
            { "op": "update_container_imports", "container_id": "ctr_esc", "add": [import] },
        ]);
        let batch = json!({ "tx_id": tx, "ops": ops });
        let r = ok(&mut server, &mut store, "stage_batch", batch);
        assert_eq!(r["op_count"], json!(5), "{r}");

        let edited = fixture_body("a").replacen("MARK", &u4(), 1);
        assert_eq!(body(&mut server, &mut store, "sym_a", Some(tx)), edited);
        assert_eq!(body(&mut server, &mut store, "sym_new", Some(tx)), all);
        ok(&mut server, &mut store, "commit", json!({ "tx_id": tx }));
        assert_eq!(body(&mut server, &mut store, "sym_a", None), edited);
        assert_eq!(body(&mut server, &mut store, "sym_new", None), all);
        let ctr = ok(
            &mut server,
            &mut store,
            "read_container",
            json!({ "container_id": "ctr_esc" }),
        );
        assert_eq!(ctr["external_imports"], json!([import]), "{ctr}");
    }

    #[test]
    fn json_rpc_wire_round_trip_is_byte_exact() {
        let (mut server, mut store) = harness();
        let tx = begin(&mut server, &mut store);
        let all = fixture_body("a");
        // A correct client escapes the backslash on the wire: two backslashes, then `u00e9`.
        let wire = serde_json::to_string(&json!({ "body": all })).expect("encode");
        assert!(wire.contains(&format!("{BS}{BS}u00e9")), "{wire}");

        let write = json!({ "tx_id": tx, "symbol_id": "sym_a", "body": all });
        rpc_call(&mut server, &mut store, "write_symbol", &write);
        let read = json!({ "symbol_id": "sym_a", "tx_id": tx });
        let staged = rpc_call(&mut server, &mut store, "read_symbol", &read);
        assert_eq!(staged["symbol"]["body"].as_str(), Some(all.as_str()));
        rpc_call(&mut server, &mut store, "commit", &json!({ "tx_id": tx }));
        let read = json!({ "symbol_id": "sym_a" });
        let committed = rpc_call(&mut server, &mut store, "read_symbol", &read);
        assert_eq!(committed["symbol"]["body"].as_str(), Some(all.as_str()));
    }

    #[test]
    fn json_decodes_a_lone_backslash_u_escape_exactly_once() {
        // The JSON boundary decodes the wire once: a lone backslash-u escape on the wire IS the
        // character (the sending client's responsibility, #66); an escaped backslash stays literal.
        let lone: Value =
            serde_json::from_str(&format!(r#"{{"body":"{}"}}"#, u4())).expect("lone escape");
        assert_eq!(lone["body"], json!(E_ACUTE.to_string()));
        let escaped: Value =
            serde_json::from_str(&format!(r#"{{"body":"{BS}{}"}}"#, u4())).expect("escaped");
        assert_eq!(escaped["body"], json!(u4()));
    }
}
