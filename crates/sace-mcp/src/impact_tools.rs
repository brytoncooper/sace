//! `find_impacted_tests` and `run_tests(impacted_only: true)`: impact-scoped test selection
//! ([`sace_engine::impact`]) over an OPEN transaction (its staged writes are the seeds) or a
//! committed ref (explicit `symbol_ids`).

use crate::test_runner::{self, ImpactRun, TestRunSpec};
use crate::{McpServer, string_list, to_json};
use sace_engine::ObjectStore;
use sace_engine::impact::{find_impacted_tests, find_impacted_tests_in_tx};
use serde_json::{Value, json};
use std::collections::BTreeSet;

impl McpServer {
    /// `tools/list` entry of `find_impacted_tests`.
    pub(crate) fn impact_tool_schema() -> Value {
        json!({
            "name": "find_impacted_tests",
            "description": "Impact-scoped test selection: transitive, cycle-safe reverse-edge BFS from the seeds (YOUR open tx's staged writes + import-changed containers, and/or symbol_ids) to every reachable test symbol (Rust #[test] / #[tokio::test] fns and test modules, TS/JS test()/it() in *.test.* / *.spec.*, Python test_* in test_*.py / *_test.py, PHP test* / #[Test] / @test in *Test.php / tests/). Returns tests, visited_symbols, suggested_filters per runner (cargo / pytest / node / phpunit) and fallback_to_full + fallback_reason when selection is not provably sound (manifest / build script / test config edit, macro seed, unresolved edges naming a visited symbol, no tests, BFS cap): then run the FULL suite",
            "inputSchema": { "type": "object", "properties": {
                "tx_id": { "type": "integer", "description": "Seeds = this open tx's staged writes (+ symbol_ids); mutually exclusive with ref" },
                "ref": { "type": "string", "description": "Ref name (default main), a SACE commit id, or a Git commit SHA; needs symbol_ids" },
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
        let plan = if let Some(tx_id) = params.get("tx_id").and_then(Value::as_u64) {
            if params.get("ref").is_some_and(|r| !r.is_null()) {
                return Err(
                    "`find_impacted_tests`: `tx_id` and `ref` are mutually exclusive".into(),
                );
            }
            let tx = self
                .commit_engine
                .active_tx(tx_id)
                .ok_or_else(|| format!("tx not found: {tx_id}"))?;
            find_impacted_tests_in_tx(store, tx, &symbols)
        } else {
            if symbols.is_empty() {
                return Err(
                    "`find_impacted_tests` needs `tx_id` or a non-empty `symbol_ids`".into(),
                );
            }
            let snapshot_id = Self::head_snapshot_id(store, ref_name)?;
            find_impacted_tests(store, &snapshot_id, &symbols, &BTreeSet::new())
        }
        .map_err(|e| e.to_string())?;
        to_json(plan)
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
