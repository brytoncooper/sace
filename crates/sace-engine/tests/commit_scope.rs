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
