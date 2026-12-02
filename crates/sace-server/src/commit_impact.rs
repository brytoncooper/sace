use sace_engine::ObjectStore;
use sace_model::{Commit, Snapshot};
use sace_store_sqlite::SqliteStore;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum ChangeCategory {
    Contract,
    Logic,
    Test,
}

#[derive(Debug, Default, Serialize)]
pub(crate) struct CommitImpactSummary {
    pub contracts_changed: usize,
    pub callers_impacted: usize,
    pub symbols_added: usize,
    pub symbols_modified: usize,
    pub symbols_removed: usize,
}

#[derive(Debug, Serialize)]
pub(crate) struct SymbolImpactMeta {
    pub category: ChangeCategory,
    pub old_signature: Option<String>,
    pub new_signature: Option<String>,
    pub callers: Vec<String>,
    pub caller_count: usize,
}

pub(crate) fn classify_symbol(
    display_name: &str,
    container_path: &str,
    contract_changed: bool,
) -> ChangeCategory {
    if contract_changed {
        ChangeCategory::Contract
    } else if ["tests/", "_test.", ".test.", ".spec."]
        .iter()
        .any(|marker| container_path.contains(marker))
        || display_name.starts_with("test_")
        || display_name == "tests"
    {
        ChangeCategory::Test
    } else {
        ChangeCategory::Logic
    }
}

pub(crate) fn analyze_commit_impact(
    store: &SqliteStore,
    commit: &Commit,
    changed_symbol_ids: &[String],
) -> (CommitImpactSummary, BTreeMap<String, SymbolImpactMeta>) {
    let mut summary = CommitImpactSummary::default();
    let mut impacts = BTreeMap::new();
    if changed_symbol_ids.is_empty() {
        return (summary, impacts);
    }

    let Ok(current) = store.get_snapshot(&commit.snapshot_id) else {
        return (summary, impacts);
    };
    let previous = if let Some(parent_id) = commit.parents.first() {
        let Ok(snapshot) = store
            .get_commit(parent_id)
            .and_then(|parent| store.get_snapshot(&parent.snapshot_id))
        else {
            return (summary, impacts);
        };
        snapshot
    } else {
        Snapshot::default()
    };

    let changed: BTreeSet<_> = changed_symbol_ids.iter().map(String::as_str).collect();
    let mut callers_by_target: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for (caller_id, caller) in current.live_symbols() {
        for edge in &caller.refs {
            if edge.to != *caller_id && changed.contains(edge.to.as_str()) {
                callers_by_target
                    .entry(edge.to.as_str())
                    .or_default()
                    .insert(caller_id.as_str());
            }
        }
    }

    let mut impacted_callers = BTreeSet::new();
    for symbol_id in changed {
        let old = previous
            .symbols
            .get(symbol_id)
            .filter(|symbol| symbol.alive);
        let new = current.symbols.get(symbol_id).filter(|symbol| symbol.alive);
        let (symbol, snapshot) = match (old, new) {
            (None, Some(symbol)) => {
                summary.symbols_added += 1;
                (symbol, &current)
            }
            (Some(_), Some(symbol)) => {
                summary.symbols_modified += 1;
                (symbol, &current)
            }
            (Some(symbol), None) => {
                summary.symbols_removed += 1;
                (symbol, &previous)
            }
            (None, None) => continue,
        };

        let old_surface = old.map(|version| &version.contract.surface);
        let new_surface = new.map(|version| &version.contract.surface);
        let contract_changed = old_surface != new_surface;
        summary.contracts_changed += usize::from(contract_changed);

        let path = snapshot
            .containers
            .get(&symbol.container_id)
            .map_or("", |container| container.path_meta.as_str());
        let caller_ids = callers_by_target.remove(symbol_id).unwrap_or_default();
        let callers = caller_ids
            .iter()
            .take(8)
            .filter_map(|id| current.symbols.get(*id))
            .map(|caller| caller.display_name.clone())
            .collect();
        let caller_count = caller_ids.len();
        impacted_callers.extend(caller_ids);

        impacts.insert(
            symbol_id.to_owned(),
            SymbolImpactMeta {
                category: classify_symbol(&symbol.display_name, path, contract_changed),
                old_signature: old_surface.filter(|_| contract_changed).cloned(),
                new_signature: new_surface.filter(|_| contract_changed).cloned(),
                callers,
                caller_count,
            },
        );
    }

    summary.callers_impacted = impacted_callers.len();
    (summary, impacts)
}

#[cfg(test)]
mod tests {
    use super::{ChangeCategory, analyze_commit_impact, classify_symbol};
    use sace_engine::ObjectStore;
    use sace_model::{Commit, Contract, DependencyEdge, EdgeKind, Snapshot, SymbolVersion};
    use sace_store_sqlite::SqliteStore;
    use std::collections::BTreeSet;

    #[test]
    fn classifies_contract_logic_and_test_symbols() {
        assert_eq!(
            classify_symbol("test_helper", "tests/helpers.rs", true),
            ChangeCategory::Contract
        );
        assert_eq!(
            classify_symbol("helper", "src/helpers.rs", false),
            ChangeCategory::Logic
        );
        for path in [
            "src/tests/helpers.rs",
            "tests/helpers.rs",
            "src/helper_test.go",
            "src/helper.test.ts",
            "src/helper.spec.ts",
        ] {
            assert_eq!(classify_symbol("helper", path, false), ChangeCategory::Test);
        }
        for name in ["tests", "test_helper"] {
            assert_eq!(
                classify_symbol(name, "src/helpers.rs", false),
                ChangeCategory::Test
            );
        }
        assert!(ChangeCategory::Contract < ChangeCategory::Logic);
        assert!(ChangeCategory::Logic < ChangeCategory::Test);
        assert_eq!(
            serde_json::to_value(ChangeCategory::Contract).ok(),
            Some(serde_json::json!("contract"))
        );
    }

    fn symbol(id: &str, signature: &str, targets: &[&str]) -> SymbolVersion {
        let mut version = SymbolVersion {
            symbol_id: id.into(),
            alive: true,
            language: "rust".into(),
            kind: "function".into(),
            display_name: id.into(),
            namespace: "value".into(),
            container_id: "fixture".into(),
            parent_id: None,
            visibility: "pub".into(),
            body: format!("{signature} {{}}"),
            doc: String::new(),
            contract: Contract::new("rust", signature),
            refs: targets
                .iter()
                .map(|target| DependencyEdge {
                    to: (*target).into(),
                    kind: EdgeKind::Calls,
                })
                .collect(),
            order_rank: 0,
            body_hash: String::new(),
            version_hash: String::new(),
            body_commit: String::new(),
            meta_commit: String::new(),
            last_commit: String::new(),
            sym_ver: 0,
            source_line: None,
        };
        version.rehash();
        version
    }

    #[test]
    fn analyzes_contract_changes_and_counts_unique_live_callers()
    -> Result<(), sace_engine::StoreError> {
        let mut store = SqliteStore::open_in_memory(4)?;
        let old_api = symbol("api", "fn api()", &[]);
        let old_test = symbol("test_logic", "fn test_logic()", &[]);
        let removed = symbol("removed", "fn removed()", &[]);
        let mut previous = Snapshot::default();
        for version in [old_api, old_test.clone(), removed.clone()] {
            previous.symbols.insert(version.symbol_id.clone(), version);
        }
        let previous_id = store.put_snapshot(previous)?;
        let parent = store.put_commit(Commit::new(
            vec![],
            previous_id,
            "fixture",
            0,
            BTreeSet::new(),
        ))?;

        let mut changed_test = old_test;
        changed_test.body = "fn test_logic() { assert!(true); }".into();
        changed_test.rehash();
        let mut current = Snapshot::default();
        for version in [
            symbol("api", "fn api(input: u32)", &["api"]),
            changed_test,
            removed.deleted(),
            symbol("added", "fn added()", &[]),
            symbol("dead_caller", "fn dead_caller()", &["api"]).deleted(),
        ] {
            current.symbols.insert(version.symbol_id.clone(), version);
        }
        for index in 0..10 {
            let id = format!("caller_{index}");
            let caller = symbol(&id, "fn caller()", &["api", "test_logic", "removed"]);
            current.symbols.insert(id, caller);
        }

        let changed = ["api", "test_logic", "removed", "added", "api"].map(str::to_owned);
        let commit = Commit::new(
            vec![parent],
            store.put_snapshot(current)?,
            "fixture",
            1,
            changed.iter().cloned().collect(),
        );
        let (summary, impacts) = analyze_commit_impact(&store, &commit, &changed);

        assert_eq!(summary.contracts_changed, 3);
        assert_eq!(summary.callers_impacted, 10);
        assert_eq!(summary.symbols_added, 1);
        assert_eq!(summary.symbols_modified, 2);
        assert_eq!(summary.symbols_removed, 1);

        let api = &impacts["api"];
        assert_eq!(api.category, ChangeCategory::Contract);
        assert_eq!(api.old_signature.as_deref(), Some("fn api()"));
        assert_eq!(api.new_signature.as_deref(), Some("fn api(input: u32)"));
        assert_eq!(api.caller_count, 10);
        assert_eq!(
            api.callers,
            [
                "caller_0", "caller_1", "caller_2", "caller_3", "caller_4", "caller_5", "caller_6",
                "caller_7",
            ]
        );
        let test_logic = &impacts["test_logic"];
        assert_eq!(test_logic.category, ChangeCategory::Test);
        assert_eq!(test_logic.old_signature, None);
        assert_eq!(test_logic.new_signature, None);
        assert_eq!(test_logic.caller_count, 10);
        assert_eq!(impacts["removed"].new_signature, None);
        assert_eq!(impacts["removed"].caller_count, 10);
        assert_eq!(impacts["added"].old_signature, None);
        Ok(())
    }
}
