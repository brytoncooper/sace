//! In-process `stage_batch` and soft tx-size advisory tests (issue #40) through the public
//! `McpServer::handle` API over a `MemoryStore` (`sace-mcp` keeps `test = false` on its lib).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "test-crate helpers (not only #[test] fns) abort on setup failure by design; \
              clippy.toml's allow-*-in-tests only covers #[test]/#[cfg(test)] items"
)]

use sace_engine::{CompatClass, LanguageAdapter, MemoryStore, SoundnessMode};
use sace_mcp::stage_batch::{DEFAULT_TX_WARN_THRESHOLD, STAGE_BATCH_OPS};
use sace_mcp::{McpServer, ToolRequest, ToolResponse};
use sace_model::{
    Container, ContainerId, Contract, Diagnostic, ProjectedContainer, Snapshot, SymbolId,
    SymbolVersion,
};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

/// Accept-everything adapter: staging and rollback, not validation, are under test.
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

fn symbol(id: &str, name: &str) -> SymbolVersion {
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
        order_rank: 0,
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
fn harness(threshold: usize) -> (McpServer, MemoryStore) {
    let mut b = symbol("sym_b", "b");
    b.order_rank = 1;
    b.rehash();
    let mut ctr = Container::new("ctr_demo", "mock", "module", "src/demo.mock", false);
    ctr.members = vec!["sym_a".into(), "sym_b".into()];
    ctr.rehash();
    let snap = Snapshot::from_maps(
        BTreeMap::from([("sym_a".into(), symbol("sym_a", "a")), ("sym_b".into(), b)]),
        BTreeMap::from([("ctr_demo".into(), ctr)]),
    );
    let (store, _root) = MemoryStore::init_with_root(snap, "main");
    (
        McpServer::new(2, 10).with_tx_warn_threshold(threshold),
        store,
    )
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

fn begin(server: &mut McpServer, store: &mut MemoryStore) -> u64 {
    call(server, store, "begin_tx", json!({})).result["tx_id"]
        .as_u64()
        .unwrap()
}

/// Exact staged state of `tx_id` (every `TxHandle` map is a `BTreeMap`: deterministic).
fn tx_state(server: &McpServer, tx_id: u64) -> String {
    format!("{:?}", server.commit_engine().active_tx(tx_id))
}

fn main_body(server: &mut McpServer, store: &mut MemoryStore, sid: &str) -> Option<String> {
    let r = call(server, store, "read_symbol", json!({ "symbol_id": sid }));
    let sym = &r.result["symbol"];
    (r.ok && sym["alive"] == json!(true)).then(|| sym["body"].as_str().unwrap().to_string())
}

#[test]
fn stage_batch_stages_every_op_kind_then_commits() {
    let (mut server, mut store) = harness(0);
    let tx = begin(&mut server, &mut store);
    let ops = json!([
        { "op": "create_container", "path": "src/extra.mock", "container_id": "ctr_extra", "external_imports": ["use x;"] },
        { "op": "create_symbol", "container_id": "ctr_extra", "symbol_id": "sym_new", "display_name": "fresh", "kind": "function", "body": "fn fresh() {}" },
        { "op": "write_symbol", "symbol_id": "sym_a", "body": "fn a() { 1 }" },
        { "op": "replace_in_symbol", "symbol_id": "sym_a", "old": "{ 1 }", "new": "{ 2 }" },
        { "op": "update_container_imports", "container_id": "ctr_extra", "add": ["use y;"] },
        { "op": "delete_symbol", "symbol_id": "sym_b" },
        { "op": "rename_symbol", "symbol_id": "sym_new", "new_name": "renamed", "update_references": false },
        { "op": "move_symbol", "symbol_id": "sym_a", "container_id": "ctr_extra" },
        { "op": "delete_container", "container_id": "ctr_demo" },
    ]);
    let r = call(
        &mut server,
        &mut store,
        "stage_batch",
        json!({ "tx_id": tx, "ops": ops }),
    );
    assert!(r.ok, "{}", r.result);
    assert_eq!(r.result["op_count"], json!(STAGE_BATCH_OPS.len()));
    for (i, op) in STAGE_BATCH_OPS.iter().enumerate() {
        let hit = r.result["results"]
            .as_array()
            .unwrap()
            .iter()
            .any(|res| res["op"] == json!(op) && res["result"]["staged"] == json!(true));
        assert!(hit, "op kind #{i} {op} staged: {}", r.result);
    }
    assert!(r.result["advisory_diagnostics"].is_array());
    assert!(
        r.result.get("warnings").is_none(),
        "threshold 0 = no advisory"
    );

    let c = call(
        &mut server,
        &mut store,
        "commit",
        json!({ "tx_id": tx, "message": "batch" }),
    );
    assert!(c.ok, "{}", c.result);
    assert_eq!(
        main_body(&mut server, &mut store, "sym_a").as_deref(),
        Some("fn a() { 2 }")
    );
    assert_eq!(
        main_body(&mut server, &mut store, "sym_new").as_deref(),
        Some("fn fresh() {}")
    );
    assert_eq!(main_body(&mut server, &mut store, "sym_b"), None, "deleted");
    let ctrs = call(&mut server, &mut store, "list_containers", json!({})).result;
    assert!(ctrs.to_string().contains("src/extra.mock"), "{ctrs}");
    assert!(!ctrs.to_string().contains("src/demo.mock"), "{ctrs}");
    let renamed = call(
        &mut server,
        &mut store,
        "read_symbol",
        json!({ "symbol_id": "sym_new" }),
    );
    assert_eq!(renamed.result["symbol"]["display_name"], "renamed");
    let moved = call(
        &mut server,
        &mut store,
        "read_symbol",
        json!({ "symbol_id": "sym_a" }),
    );
    assert_eq!(moved.result["path"], "src/extra.mock");
}

#[test]
fn stage_batch_mid_batch_failure_restores_the_exact_pre_batch_tx() {
    let (mut server, mut store) = harness(0);
    let tx = begin(&mut server, &mut store);
    let pre = call(
        &mut server,
        &mut store,
        "write_symbol",
        json!({ "tx_id": tx, "symbol_id": "sym_a", "body": "fn a() { pre }" }),
    );
    assert!(pre.ok, "{}", pre.result);
    let before = tx_state(&server, tx);
    let ops = json!([
        { "op": "create_container", "path": "src/extra.mock", "container_id": "ctr_extra" },
        { "op": "create_symbol", "container_id": "ctr_extra", "symbol_id": "sym_new", "display_name": "fresh", "body": "fn fresh() {}" },
        { "op": "delete_symbol", "symbol_id": "sym_b" },
        { "op": "write_symbol", "symbol_id": "sym_missing", "body": "fn missing() {}" },
        { "op": "write_symbol", "symbol_id": "sym_a", "body": "fn a() { never }" },
    ]);
    let r = call(
        &mut server,
        &mut store,
        "stage_batch",
        json!({ "tx_id": tx, "ops": ops }),
    );
    assert!(!r.ok, "{}", r.result);
    assert_eq!(r.result["op_index"], json!(3), "{}", r.result);
    assert_eq!(r.result["op"], json!("write_symbol"));
    assert_eq!(r.result["rolled_back_ops"], json!(3));
    assert_eq!(r.result["tx_alive"], json!(true));
    assert!(
        r.result["error"]
            .as_str()
            .unwrap()
            .contains("symbol not found"),
        "{}",
        r.result
    );
    assert_eq!(
        tx_state(&server, tx),
        before,
        "tx is exactly as before the batch"
    );

    // The tx is still usable: it commits the pre-batch write and nothing of the batch.
    let c = call(&mut server, &mut store, "commit", json!({ "tx_id": tx }));
    assert!(c.ok, "{}", c.result);
    assert_eq!(
        main_body(&mut server, &mut store, "sym_a").as_deref(),
        Some("fn a() { pre }")
    );
    assert_eq!(
        main_body(&mut server, &mut store, "sym_b").as_deref(),
        Some("fn b() {}")
    );
    assert_eq!(main_body(&mut server, &mut store, "sym_new"), None);
    let ctrs = call(&mut server, &mut store, "list_containers", json!({})).result;
    assert!(!ctrs.to_string().contains("src/extra.mock"), "{ctrs}");
}

#[test]
fn malformed_batches_stage_nothing() {
    let (mut server, mut store) = harness(0);
    let tx = begin(&mut server, &mut store);
    let before = tx_state(&server, tx);
    let write = json!({ "op": "write_symbol", "symbol_id": "sym_a", "body": "fn a() { 2 }" });
    for (bad, needle) in [
        (json!({ "op": "commit" }), "unsupported op"),
        (json!({ "op": "stage_batch", "ops": [] }), "unsupported op"),
        (json!({ "symbol_id": "sym_a" }), "missing string field `op`"),
        (
            json!({ "op": "write_symbol", "tx_id": tx + 1, "symbol_id": "sym_a", "body": "x" }),
            "differs from the batch tx_id",
        ),
        (json!("write_symbol"), "must be an object"),
    ] {
        let r = call(
            &mut server,
            &mut store,
            "stage_batch",
            json!({ "tx_id": tx, "ops": [write.clone(), bad] }),
        );
        assert!(!r.ok, "{}", r.result);
        assert_eq!(r.result["op_index"], json!(1), "{}", r.result);
        assert_eq!(r.result["tx_alive"], json!(true));
        assert!(
            r.result["error"].as_str().unwrap().contains(needle),
            "{}",
            r.result
        );
        assert_eq!(tx_state(&server, tx), before, "nothing staged for {needle}");
    }
    let r = call(
        &mut server,
        &mut store,
        "stage_batch",
        json!({ "tx_id": tx, "ops": "nope" }),
    );
    assert!(!r.ok && r.result["tx_alive"] == json!(true), "{}", r.result);
    let r = call(
        &mut server,
        &mut store,
        "stage_batch",
        json!({ "tx_id": 9999, "ops": [write] }),
    );
    assert!(
        !r.ok && r.result["tx_alive"] == json!(false),
        "{}",
        r.result
    );
    assert_eq!(tx_state(&server, tx), before);
}

#[test]
fn tx_size_advisory_fires_at_the_threshold_and_never_blocks_commit() {
    assert_eq!(DEFAULT_TX_WARN_THRESHOLD, 20);
    assert_eq!(
        McpServer::new(2, 10).tx_warn_threshold(),
        DEFAULT_TX_WARN_THRESHOLD
    );
    let (mut server, mut store) = harness(3);
    let tx = begin(&mut server, &mut store);
    let r = call(
        &mut server,
        &mut store,
        "write_symbol",
        json!({ "tx_id": tx, "symbol_id": "sym_a", "body": "fn a() { 1 }" }),
    );
    assert!(
        r.ok && r.result.get("warnings").is_none(),
        "1 < 3: {}",
        r.result
    );
    let r = call(
        &mut server,
        &mut store,
        "delete_symbol",
        json!({ "tx_id": tx, "symbol_id": "sym_b" }),
    );
    assert!(
        r.ok && r.result.get("warnings").is_none(),
        "2 < 3: {}",
        r.result
    );
    let r = call(
        &mut server,
        &mut store,
        "stage_batch",
        json!({ "tx_id": tx, "ops": [
        { "op": "create_container", "path": "src/extra.mock", "container_id": "ctr_extra" },
        { "op": "create_symbol", "container_id": "ctr_extra", "symbol_id": "sym_new", "display_name": "fresh", "body": "fn fresh() {}" },
    ] }),
    );
    assert!(r.ok, "{}", r.result);
    let warnings = r.result["warnings"].as_array().unwrap();
    assert_eq!(
        warnings.len(),
        1,
        "one advisory for the whole batch: {}",
        r.result
    );
    let text = warnings[0].as_str().unwrap();
    assert!(
        text.contains("4 staged items") && text.contains("threshold 3"),
        "{text}"
    );
    assert!(
        text.contains("create_branch") && text.contains("commit"),
        "{text}"
    );
    for res in r.result["results"].as_array().unwrap() {
        assert!(
            res["result"].get("warnings").is_none(),
            "per-op results stay clean: {res}"
        );
    }
    // Read tools never carry it; commit is not blocked.
    let read = call(
        &mut server,
        &mut store,
        "read_symbol",
        json!({ "symbol_id": "sym_a", "tx_id": tx }),
    );
    assert!(read.result.get("warnings").is_none());
    let c = call(&mut server, &mut store, "commit", json!({ "tx_id": tx }));
    assert!(c.ok, "{}", c.result);

    // `0` disables it however large the tx grows.
    let (mut server, mut store) = harness(0);
    let tx = begin(&mut server, &mut store);
    for (sid, body) in [("sym_a", "fn a() { 3 }"), ("sym_b", "fn b() { 3 }")] {
        let r = call(
            &mut server,
            &mut store,
            "write_symbol",
            json!({ "tx_id": tx, "symbol_id": sid, "body": body }),
        );
        assert!(r.ok && r.result.get("warnings").is_none(), "{}", r.result);
    }
}

#[test]
fn stage_batch_schema_lists_every_op_kind() {
    let tools = McpServer::tool_schemas();
    let schema = tools
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == json!("stage_batch"))
        .expect("stage_batch advertised");
    assert_eq!(
        schema["inputSchema"]["properties"]["ops"]["items"]["properties"]["op"]["enum"],
        json!(STAGE_BATCH_OPS)
    );
    assert_eq!(schema["inputSchema"]["required"], json!(["tx_id", "ops"]));
}

#[test]
fn standalone_staging_receipts_opt_in_to_refs() {
    for include_refs in [false, true] {
        let (mut server, mut store) = harness(0);
        let tx = begin(&mut server, &mut store);
        let calls = [
            (
                "write_symbol",
                json!({ "symbol_id": "sym_a", "body": "fn a() { 1 }" }),
            ),
            (
                "replace_in_symbol",
                json!({ "symbol_id": "sym_a", "old": "{ 1 }", "new": "{ 2 }" }),
            ),
            (
                "create_symbol",
                json!({
                    "symbol_id": "sym_c",
                    "display_name": "c",
                    "body": "fn c() {}",
                    "container_id": "ctr_demo"
                }),
            ),
        ];
        for (tool, mut args) in calls {
            args["tx_id"] = json!(tx);
            if include_refs {
                args["include_refs"] = json!(true);
            }
            let staged = call(&mut server, &mut store, tool, args);
            assert!(staged.ok, "{tool}: {}", staged.result);
            assert_eq!(staged.result.get("refs").is_some(), include_refs, "{tool}");
            if include_refs {
                assert!(
                    staged.result["refs"].is_array(),
                    "{tool}: {}",
                    staged.result
                );
            }
        }
    }
}

#[test]
fn apply_edits_preserves_same_file_siblings_and_returns_fresh_conflicts() {
    let (mut server, mut store) = harness(0);
    let base = call(&mut server, &mut store, "head", json!({})).result["commit_id"].clone();
    let mut edit = |symbol: &str, body: &str| {
        call(
            &mut server,
            &mut store,
            "apply_edits",
            json!({
                "base_commit": base,
                "ops": [{ "op": "write_symbol", "symbol_id": symbol, "body": body }],
            }),
        )
    };
    // Three interleaved writers start from the same revision. Only the stale overwrite fails.
    let a = edit("sym_a", "fn a() { 1 }");
    assert!(a.ok, "{}", a.result);
    let b = edit("sym_b", "fn b() { 2 }");
    assert!(b.ok, "{}", b.result);
    let stale = edit("sym_a", "fn a() { 3 }");
    assert!(!stale.ok, "{}", stale.result);
    assert_eq!(stale.result["code"], "WriteConflict");
    assert_eq!(stale.result["conflicting_symbols"], json!(["sym_a"]));
    assert_eq!(stale.result["fresh_symbols"][0]["body"], "fn a() { 1 }");
    assert_eq!(stale.result["tx_alive"], false);
    assert_eq!(server.commit_engine().active_tx_count(), 0);
    assert_eq!(
        main_body(&mut server, &mut store, "sym_a").as_deref(),
        Some("fn a() { 1 }")
    );
    assert_eq!(
        main_body(&mut server, &mut store, "sym_b").as_deref(),
        Some("fn b() { 2 }")
    );
}

#[test]
fn apply_edits_warned_version_is_still_stale_until_reread() {
    let (mut server, mut store) = harness(0);
    let read = call(
        &mut server,
        &mut store,
        "read_symbol",
        json!({ "symbol_id": "sym_a" }),
    );
    assert!(read.ok, "{}", read.result);
    let advanced = server.handle(
        &mut store,
        &OpenAdapter,
        &ToolRequest {
            session_id: "other".into(),
            tool: "apply_edits".into(),
            params: json!({
                "ops": [{ "op": "write_symbol", "symbol_id": "sym_a", "body": "fn a() { 1 }" }],
            }),
        },
    );
    assert!(advanced.ok, "{}", advanced.result);
    let warn = call(&mut server, &mut store, "head", json!({}));
    assert_eq!(warn.warnings.shown[0].symbol_id, "sym_a");
    let args = json!({
        "ops": [{ "op": "write_symbol", "symbol_id": "sym_a", "body": "fn a() { 2 }" }],
    });
    let stale = call(&mut server, &mut store, "apply_edits", args.clone());
    assert!(!stale.ok, "{}", stale.result);
    assert_eq!(stale.result["code"], "WriteConflict");
    assert_eq!(stale.result["fresh_symbols"][0]["body"], "fn a() { 1 }");
    let body = main_body(&mut server, &mut store, "sym_a");
    assert_eq!(body.as_deref(), Some("fn a() { 1 }"));
    let retry = call(&mut server, &mut store, "apply_edits", args);
    assert!(retry.ok, "{}", retry.result);
}

#[test]
fn apply_edits_detects_stale_contracts_without_rejecting_other_body_changes() {
    let (mut server, mut store) = harness(0);
    let read = call(
        &mut server,
        &mut store,
        "read_symbol",
        json!({ "symbol_id": "sym_b" }),
    );
    assert!(read.ok, "{}", read.result);
    for (body, contract, code) in [
        ("fn b() { 42 }", "fn b()", None),
        ("fn b(x: i32) { x }", "fn b(x: i32)", Some("StaleRead")),
    ] {
        let changed = server.handle(
            &mut store,
            &OpenAdapter,
            &ToolRequest {
                session_id: "other".into(),
                tool: "apply_edits".into(),
                params: json!({
                    "ops": [{ "op": "write_symbol", "symbol_id": "sym_b",
                        "body": body, "contract_surface": contract }],
                }),
            },
        );
        assert!(changed.ok, "{}", changed.result);
        let result = call(
            &mut server,
            &mut store,
            "apply_edits",
            json!({ "ops": [{ "op": "write_symbol", "symbol_id": "sym_a", "body": "fn a() { 1 }" }] }),
        );
        if let Some(code) = code {
            assert!(!result.ok, "{}", result.result);
            assert_eq!(result.result["code"], code);
            assert_eq!(
                result.result["fresh_symbols"][0]["contract"]["surface"],
                contract
            );
        } else {
            assert!(result.ok, "{}", result.result);
        }
    }
}

#[test]
fn apply_edits_stage_errors_obey_keep_tx_on_error() {
    for keep in [false, true] {
        let (mut server, mut store) = harness(0);
        let stage_error = call(
            &mut server,
            &mut store,
            "apply_edits",
            json!({
                "keep_tx_on_error": keep,
                "ops": [
                    { "op": "write_symbol", "symbol_id": "sym_a", "body": "fn a() { 1 }" },
                    { "op": "write_symbol", "symbol_id": "missing", "body": "fn missing() {}" },
                ],
            }),
        );
        assert!(!stage_error.ok, "{}", stage_error.result);
        assert_eq!(stage_error.result["op_index"], 1);
        assert_eq!(stage_error.result["tx_alive"], keep);
        assert_eq!(stage_error.result.get("tx_id").is_some(), keep);
        assert_eq!(server.commit_engine().active_tx_count(), usize::from(keep));
        if keep {
            let id = stage_error.result["tx_id"].as_u64().unwrap();
            let staged = server.commit_engine().active_tx(id).unwrap();
            assert_eq!(staged.staged_len(), 0);
            assert!(call(&mut server, &mut store, "abort", json!({ "tx_id": id })).ok);
        }
        assert_eq!(
            main_body(&mut server, &mut store, "sym_a").as_deref(),
            Some("fn a() {}")
        );
    }
}
