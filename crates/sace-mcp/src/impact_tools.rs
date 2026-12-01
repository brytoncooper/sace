//! `find_impacted_tests` and `run_tests(impacted_only: true)`: impact-scoped test selection
//! ([`sace_engine::impact`]) over an OPEN transaction (its staged writes are the seeds) or a
//! committed ref (explicit `symbol_ids`).

use crate::test_runner::{self, ImpactRun, TestRunSpec};
use crate::{McpServer, repo_config, string_list, to_json};
use sace_engine::ObjectStore;
use sace_engine::impact::{find_impacted_tests, find_impacted_tests_in_tx};
use serde_json::{Value, json};
use std::collections::BTreeSet;

impl McpServer {
    /// `tools/list` entry of `find_impacted_tests`.
    pub(crate) fn impact_tool_schema() -> Value {
        json!({
            "name": "find_impacted_tests",
            "description": "Impact-scoped test selection: cycle-safe reverse-edge BFS from seeds (YOUR open tx's staged writes + import-changed containers, and/or symbol_ids) to reachable tests (Rust #[test], TS/JS test() / it() in *.test.* / *.spec.*, Python test_*, PHP *Test.php). Returns tests, visited_symbols, suggested_filters per runner, and fallback_to_full + fallback_reason when selection is not provably sound (manifest / build / test-config edit, macro seed, unresolved edge, no tests, BFS cap): then run the FULL suite; suites: tests per sace.toml suite",
            "inputSchema": { "type": "object", "properties": {
                "tx_id": { "type": "integer", "description": "Seeds = this open tx's staged writes; exclusive with ref" },
                "ref": { "type": "string", "description": "Ref, commit id or Git SHA (default main); needs symbol_ids" },
                "symbol_ids": { "type": "array", "items": { "type": "string" }, "description": "Extra (or, without tx_id, the only) seed symbols" }
            } }
        })
    }

    /// `find_impacted_tests`: the exact [`sace_engine::ImpactTestPlan`] JSON.
    pub(crate) fn find_impacted_tests_tool(
        &self,
        store: &dyn ObjectStore,
        params: &Value,
        ref_name: &str,
    ) -> Result<Value, String> {
        let symbols: BTreeSet<String> = string_list(params, "symbol_ids")?
            .unwrap_or_default()
            .into_iter()
            .collect();
        let (plan, config) = if let Some(tx_id) = params.get("tx_id").and_then(Value::as_u64) {
            if params.get("ref").is_some_and(|r| !r.is_null()) {
                return Err(
                    "`find_impacted_tests`: `tx_id` and `ref` are mutually exclusive".into(),
                );
            }
            let tx = self
                .commit_engine
                .active_tx(tx_id)
                .ok_or_else(|| format!("tx not found: {tx_id}"))?;
            let plan = find_impacted_tests_in_tx(store, tx, &symbols);
            (
                plan,
                repo_config::snapshot::load_in_tx(store, &self.commit_engine, tx),
            )
        } else {
            if symbols.is_empty() {
                return Err(
                    "`find_impacted_tests` needs `tx_id` or a non-empty `symbol_ids`".into(),
                );
            }
            let snapshot_id = Self::head_snapshot_id(store, ref_name)?;
            let plan = find_impacted_tests(store, &snapshot_id, &symbols, &BTreeSet::new());
            (plan, repo_config::snapshot::load(store, &snapshot_id))
        };
        let plan = plan.map_err(|e| e.to_string())?;
        let mut out = to_json(&plan)?;
        if let Value::Object(fields) = &mut out {
            match config {
                Ok(Some(config)) if !config.tests.is_empty() => {
                    let (suites, unmatched) = suites_json(&config, &plan);
                    fields.insert("suites".into(), suites);
                    fields.insert("unmatched_tests".into(), unmatched);
                }
                Ok(_) => {}
                // Selection still answers; the config problem is reported beside it.
                Err(e) => {
                    fields.insert("config_error".into(), json!(e.to_string()));
                }
            }
        }
        Ok(out)
    }

    /// `run_tests` with `impacted_only`: narrow `spec` to the open tx's impacted tests (see
    /// [`test_runner::apply_impact_plan_in`], which reads runner manifests under `repo_root`); a
    /// no-op when `impacted_only` is false.
    pub(crate) fn impacted_run_spec(
        &self,
        store: &dyn ObjectStore,
        tx_id: Option<u64>,
        impacted_only: bool,
        spec: TestRunSpec,
    ) -> Result<(TestRunSpec, ImpactRun), String> {
        if !impacted_only {
            return Ok((spec, ImpactRun::default()));
        }
        let tx_id = tx_id.ok_or(
            "`impacted_only` requires `tx_id` (impact is computed from the tx's staged writes)",
        )?;
        let tx = self
            .commit_engine
            .active_tx(tx_id)
            .ok_or_else(|| format!("tx not found: {tx_id}"))?;
        let plan =
            find_impacted_tests_in_tx(store, tx, &BTreeSet::new()).map_err(|e| e.to_string())?;
        Ok(test_runner::apply_impact_plan_in(
            spec,
            &plan,
            self.repo_root(),
        ))
    }
}

/// `{ suite: { "command": [...], "tests": [paths] } }`: the impacted test files of `plan` grouped
/// by the `sace.toml` suites whose `match` globs select them (#142), and the impacted test files
/// no suite matches.
fn suites_json(
    config: &repo_config::RepoConfig,
    plan: &sace_engine::ImpactTestPlan,
) -> (Value, Value) {
    let mut by_suite: std::collections::BTreeMap<String, BTreeSet<&str>> = config
        .tests
        .keys()
        .map(|k| (k.clone(), BTreeSet::new()))
        .collect();
    let mut unmatched: BTreeSet<&str> = BTreeSet::new();
    for test in &plan.tests {
        let names = config.suites_for_path(&test.path, None);
        if names.is_empty() {
            unmatched.insert(test.path.as_str());
        }
        for name in names {
            by_suite.entry(name).or_default().insert(test.path.as_str());
        }
    }
    let mut out = serde_json::Map::new();
    for (name, tests) in by_suite {
        let command = config.tests.get(&name).map(|s| s.command.clone());
        out.insert(name, json!({ "command": command, "tests": tests }));
    }
    (Value::Object(out), json!(unmatched))
}
