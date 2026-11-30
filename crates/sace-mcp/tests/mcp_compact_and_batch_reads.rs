//! Regression tests for #69 (compact MCP JSON, empty-warnings omission, `list_containers` compact),
//! #70 (slim `read_symbol` + opt-in context pack + read-set preservation), #71 (deduplicated batch
//! `read_symbols` for snapshot and open-tx reads), slim `stage_batch` replies, and `grep_graph` `path_prefix`.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "test-crate helpers abort on setup failure by design"
)]

use sace_engine::{CompatClass, LanguageAdapter, MemoryStore, SoundnessMode};
use sace_mcp::{McpServer, ToolRequest, ToolResponse};
use sace_model::{
    Container, ContainerId, Contract, DependencyEdge, Diagnostic, EdgeKind, ProjectedContainer,
    Snapshot, SymbolId, SymbolVersion,
};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug)]
struct SimpleAdapter;

impl LanguageAdapter for SimpleAdapter {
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
    fn analyze_symbol(
        &self,
        _snapshot: &Snapshot,
        sv: &SymbolVersion,
    ) -> Result<(BTreeSet<DependencyEdge>, Contract), String> {
        let sig = sv
            .body
            .split('{')
            .next()
            .unwrap_or(&sv.body)
            .trim()
            .to_string();
        Ok((sv.refs.clone(), Contract::new("mock", sig)))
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
        Err("not needed".into())
    }
}

fn sym(id: &str, ctr_id: &str, name: &str, body: &str, order: u32, deps: &[&str]) -> SymbolVersion {
    let mut sv = SymbolVersion {
        symbol_id: id.into(),
        alive: true,
        language: "mock".into(),
        kind: "function".into(),
        display_name: name.into(),
        namespace: "value".into(),
        container_id: ctr_id.into(),
        parent_id: None,
        visibility: "exported".into(),
        body: body.into(),
        doc: String::new(),
        contract: Contract::new("mock", body.split('{').next().unwrap_or(body).trim()),
        refs: deps
            .iter()
            .map(|d| DependencyEdge {
                kind: EdgeKind::Calls,
                to: (*d).into(),
            })
            .collect(),
        order_rank: u64::from(order),
        body_hash: String::new(),
        version_hash: String::new(),
        body_commit: String::new(),
        meta_commit: String::new(),
        last_commit: String::new(),
        sym_ver: 0,
        source_line: Some(order * 10 + 1),
    };
    sv.rehash();
    sv
}

fn seeded() -> (McpServer, MemoryStore) {
    let mut c1 = Container::new("ctr_a", "mock", "module", "pkg/a/mod.mock", false);
    c1.external_imports = vec!["import std".into()];
    c1.members = vec!["sym_1".into(), "sym_2".into(), "sym_3".into()];
    c1.rehash();

    let mut c2 = Container::new("ctr_b", "mock", "module", "pkg/b/helper.mock", false);
    c2.external_imports = vec!["import io".into()];
    c2.members = vec!["sym_dep".into()];
    c2.rehash();

    let snap = Snapshot::from_maps(
        BTreeMap::from([
            (
                "sym_1".into(),
                sym(
                    "sym_1",
                    "ctr_a",
                    "one",
                    "fn one() { needle(); dep(); }",
                    0,
                    &["sym_dep"],
                ),
            ),
            (
                "sym_2".into(),
                sym(
                    "sym_2",
                    "ctr_a",
                    "two",
                    "fn two() { dep(); }",
                    1,
                    &["sym_dep"],
                ),
            ),
            (
                "sym_3".into(),
                sym("sym_3", "ctr_a", "three", "fn three() {}", 2, &[]),
            ),
            (
                "sym_dep".into(),
                sym("sym_dep", "ctr_b", "dep", "fn dep() { needle(); }", 0, &[]),
            ),
        ]),
        BTreeMap::from([("ctr_a".into(), c1), ("ctr_b".into(), c2)]),
    );
    let (store, _root) = MemoryStore::init_with_root(snap, "main");
    (McpServer::new(2, 10), store)
}

fn call(
    server: &mut McpServer,
    store: &mut MemoryStore,
    sess: &str,
    tool: &str,
    params: Value,
) -> ToolResponse {
    server.handle(
        store,
        &SimpleAdapter,
        &ToolRequest {
            session_id: sess.into(),
            tool: tool.into(),
            params,
        },
    )
}

#[test]
fn compact_json_omits_pretty_whitespace_and_empty_warnings() {
    let (mut server, mut store) = seeded();
    let msg = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": { "name": "list_containers", "arguments": {} }
    });
    let reply = server
        .handle_jsonrpc(&mut store, &SimpleAdapter, "s1", &msg)
        .unwrap();
    let text = reply["result"]["content"][0]["text"].as_str().unwrap();
    assert!(!text.contains("\n  "), "expected compact JSON, got: {text}");
    let parsed: Value = serde_json::from_str(text).unwrap();
    assert!(
        parsed.get("warnings").is_none(),
        "empty warnings should be omitted: {text}"
    );
    assert_eq!(parsed["ok"], json!(true));
}

#[test]
fn list_containers_compact_and_paths_only_modes() {
    let (mut server, mut store) = seeded();
    let full = call(&mut server, &mut store, "s1", "list_containers", json!({}));
    let compact = call(
        &mut server,
        &mut store,
        "s1",
        "list_containers",
        json!({ "compact": true }),
    );
    let paths_only = call(
        &mut server,
        &mut store,
        "s1",
        "list_containers",
        json!({ "paths_only": true }),
    );
    assert!(full.ok && compact.ok && paths_only.ok);
    assert_eq!(
        compact.result["containers"],
        json!(["pkg/a/mod.mock (ctr_a, 3)", "pkg/b/helper.mock (ctr_b, 1)"])
    );
    assert_eq!(
        paths_only.result["containers"],
        json!(["pkg/a/mod.mock", "pkg/b/helper.mock"])
    );
    assert!(
        serde_json::to_string(&compact.result).unwrap().len()
            < serde_json::to_string(&full.result).unwrap().len()
    );
}

#[test]
fn read_symbol_slim_by_default_opt_in_context_and_preserves_stale_warnings() {
    let (mut server, mut store) = seeded();
    let slim = call(
        &mut server,
        &mut store,
        "reader",
        "read_symbol",
        json!({ "symbol_id": "sym_1" }),
    );
    assert!(slim.ok, "{}", slim.result);
    assert!(slim.result.get("container_outline").is_none());
    assert!(slim.result.get("dependency_contracts").is_none());
    assert!(slim.result.get("container_imports").is_none());
    assert!(slim.result["symbol"].get("body_hash").is_none());
    assert!(slim.result["symbol"].get("refs").is_none());
    assert_eq!(
        slim.result["symbol"]["body"],
        json!("fn one() { needle(); dep(); }")
    );

    let full = call(
        &mut server,
        &mut store,
        "reader2",
        "read_symbol",
        json!({
            "symbol_id": "sym_1",
            "include_outline": true,
            "include_deps": true,
            "include_imports": true,
            "include_metadata": true,
        }),
    );
    assert!(full.ok, "{}", full.result);
    assert_eq!(
        full.result["container_outline"].as_array().unwrap().len(),
        2
    );
    assert_eq!(
        full.result["dependency_contracts"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(full.result["container_imports"], json!(["import std"]));
    assert!(full.result["symbol"].get("body_hash").is_some());
    assert!(
        serde_json::to_string(&slim.result).unwrap().len() * 2
            < serde_json::to_string(&full.result).unwrap().len()
    );

    // Even though `reader` omitted dependency_contracts, `sym_dep` must still be tracked in its
    // warning cursor when another agent changes `sym_dep`'s contract.
    let tx = call(&mut server, &mut store, "writer", "begin_tx", json!({})).result["tx_id"]
        .as_u64()
        .unwrap();
    assert!(
        call(
            &mut server,
            &mut store,
            "writer",
            "write_symbol",
            json!({ "tx_id": tx, "symbol_id": "sym_dep", "body": "fn dep(x: i32) { needle(); }" }),
        )
        .ok
    );
    assert!(
        call(
            &mut server,
            &mut store,
            "writer",
            "commit",
            json!({ "tx_id": tx, "message": "change dep sig" }),
        )
        .ok
    );
    let probe = call(&mut server, &mut store, "reader", "head", json!({}));
    assert!(
        probe
            .warnings
            .shown
            .iter()
            .any(|w| w.symbol_id == "sym_dep"),
        "expected stale warning for sym_dep even with include_deps=false: {:?}",
        probe.warnings
    );
}

#[test]
fn read_symbols_deduplicates_containers_outlines_deps_and_supports_tx_overlay() {
    let (mut server, mut store) = seeded();
    let batch = call(
        &mut server,
        &mut store,
        "s1",
        "read_symbols",
        json!({
            "symbol_ids": ["sym_1", "sym_2", "missing_id"],
            "include_outline": true,
            "include_deps": true,
            "include_imports": true,
        }),
    );
    assert!(batch.ok, "{}", batch.result);
    let syms = batch.result["symbols"].as_array().unwrap();
    assert_eq!(syms.len(), 3);
    assert_eq!(syms[0]["symbol"]["symbol_id"], json!("sym_1"));
    assert_eq!(syms[1]["symbol"]["symbol_id"], json!("sym_2"));
    assert!(syms[2]["error"].as_str().unwrap().contains("missing_id"));

    // ctr_a emitted once, outline omits sym_1 and sym_2 (leaving only sym_3).
    let ctrs = batch.result["containers"].as_object().unwrap();
    assert_eq!(ctrs.len(), 1);
    let outline = ctrs["ctr_a"]["outline"].as_array().unwrap();
    assert_eq!(outline.len(), 1);
    assert_eq!(outline[0]["symbol_id"], json!("sym_3"));
    assert_eq!(ctrs["ctr_a"]["imports"], json!(["import std"]));

    // sym_dep is depended on by both sym_1 and sym_2, emitted once in dependency_contracts.
    let deps = batch.result["dependency_contracts"].as_array().unwrap();
    assert_eq!(deps.len(), 1);
    assert_eq!(deps[0]["symbol_id"], json!("sym_dep"));

    // Open-tx overlay visibility in read_symbols(tx_id) + slim stage_batch reply.
    let tx = call(&mut server, &mut store, "s1", "begin_tx", json!({})).result["tx_id"]
        .as_u64()
        .unwrap();
    let staged = call(
        &mut server,
        &mut store,
        "s1",
        "stage_batch",
        json!({
            "tx_id": tx,
            "ops": [
                { "op": "replace_in_symbol", "symbol_id": "sym_1", "old": "needle()", "new": "updated()" }
            ]
        }),
    );
    assert!(staged.ok, "{}", staged.result);
    let op_res = &staged.result["results"][0]["result"];
    assert_eq!(op_res["staged"], json!(true));
    assert!(
        op_res.get("symbol").is_none(),
        "stage_batch must not echo full symbol: {op_res}"
    );

    let tx_batch = call(
        &mut server,
        &mut store,
        "s1",
        "read_symbols",
        json!({ "tx_id": tx, "symbol_ids": ["sym_1", "sym_2"] }),
    );
    assert!(tx_batch.ok, "{}", tx_batch.result);
    assert_eq!(tx_batch.result["symbols"][0]["staged"], json!(true));
    assert_eq!(
        tx_batch.result["symbols"][0]["symbol"]["body"],
        json!("fn one() { updated(); dep(); }")
    );
    assert_eq!(tx_batch.result["symbols"][1]["staged"], json!(false));
}

#[test]
fn grep_graph_path_prefix_scopes_results() {
    let (mut server, mut store) = seeded();
    let all = call(
        &mut server,
        &mut store,
        "s1",
        "grep_graph",
        json!({ "pattern": "needle" }),
    );
    let scoped = call(
        &mut server,
        &mut store,
        "s1",
        "grep_graph",
        json!({ "pattern": "needle", "path_prefix": "pkg/a/" }),
    );
    assert_eq!(all.result["hits"].as_array().unwrap().len(), 2);
    let hits = scoped.result["hits"].as_array().unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0]["path"], json!("pkg/a/mod.mock"));
}
