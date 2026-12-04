//! #259: `[[policy.forbid_import]]` rules see TypeScript imports, which this adapter keeps as
//! symbols rather than container `external_imports`, both when a write is staged and again at
//! commit; and a denied write is refused before the compiler-backed advisory validation runs.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test-crate helpers (not only #[test] fns) abort on setup failure by design; \
              clippy.toml's allow-*-in-tests only covers #[test]/#[cfg(test)] items"
)]

use sace_adapter_ts::TsAdapter;
use sace_engine::{
    CommitEngine, CommitError, CompatClass, LanguageAdapter, MemoryStore, ParsedSymbol,
    SoundnessMode, SymbolAnalysis, TxId,
};
use sace_model::{
    ContainerId, Contract, DependencyEdge, Diagnostic, ForbidImportRule, ProjectedContainer,
    RepoPolicy, Snapshot, SymbolId, SymbolVersion,
};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

const RULE: &str = "no-node-builtins";

/// Every TypeScript / JavaScript form that names the forbidden `node:util` module.
const FORBIDDEN: &[&str] = &[
    "import { inspect } from 'node:util';",
    "import type { InspectOptions } from \"node:util\";",
    "import 'node:util';",
    "import * as util from 'node:util';",
    "import util = require('node:util');",
    "export { inspect } from 'node:util';",
    "export type { InspectOptions } from 'node:util';",
    "export * from 'node:util';",
    "const util = require('node:util');",
    "const { inspect } = require(`node:util`);",
    "export async function load() {\n  return import('node:util');\n}",
    "type Util = typeof import('node:util');",
];

/// The real TypeScript adapter with a counting, always-green `validate_scoped`, so the policy
/// behavior is independent of an installed `tsgo` / `tsc`.
#[derive(Default)]
struct Counted {
    ts: TsAdapter,
    validations: AtomicUsize,
}

impl Counted {
    fn validations(&self) -> usize {
        self.validations.load(Ordering::Relaxed)
    }
}

impl LanguageAdapter for Counted {
    fn language(&self) -> &str {
        self.ts.language()
    }

    fn soundness_mode(&self) -> SoundnessMode {
        self.ts.soundness_mode()
    }

    fn compute_derived_writes(
        &self,
        snapshot: &Snapshot,
        writes: &BTreeMap<SymbolId, SymbolVersion>,
    ) -> BTreeMap<SymbolId, SymbolVersion> {
        self.ts.compute_derived_writes(snapshot, writes)
    }

    fn classify_compat(&self, old: &Contract, new: &Contract) -> CompatClass {
        self.ts.classify_compat(old, new)
    }

    fn impacted(&self, snapshot: &Snapshot, target: &SymbolId) -> BTreeSet<SymbolId> {
        self.ts.impacted(snapshot, target)
    }

    fn validate_scoped(
        &self,
        _snapshot: &Snapshot,
        _to_check: &BTreeSet<SymbolId>,
    ) -> Result<(), Vec<Diagnostic>> {
        self.validations.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    fn project_container(
        &self,
        snapshot: &Snapshot,
        container_id: &ContainerId,
    ) -> Result<ProjectedContainer, String> {
        self.ts.project_container(snapshot, container_id)
    }

    fn analyze_symbol(
        &self,
        snapshot: &Snapshot,
        symbol: &SymbolVersion,
    ) -> Result<(BTreeSet<DependencyEdge>, Contract), String> {
        self.ts.analyze_symbol(snapshot, symbol)
    }

    fn analyze_symbol_with_doc(
        &self,
        snapshot: &Snapshot,
        symbol: &SymbolVersion,
    ) -> Result<SymbolAnalysis, String> {
        self.ts.analyze_symbol_with_doc(snapshot, symbol)
    }

    fn parse_symbol(&self, body: &str) -> Result<ParsedSymbol, String> {
        self.ts.parse_symbol(body)
    }

    fn import_repo(&self, repo_root: &str) -> Result<Snapshot, String> {
        self.ts.import_repo(repo_root)
    }

    fn module_requests(&self, symbol: &SymbolVersion) -> Vec<String> {
        self.ts.module_requests(symbol)
    }
}

struct Fixture {
    dir: PathBuf,
    adapter: Counted,
    store: MemoryStore,
    engine: CommitEngine,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn policy() -> RepoPolicy {
    RepoPolicy {
        forbid_imports: vec![ForbidImportRule {
            id: RULE.into(),
            from: vec!["src/**".into()],
            to: vec!["node:".into(), "child_process".into()],
        }],
        ..RepoPolicy::default()
    }
}

impl Fixture {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "sace-ts-forbid-import-{tag}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(
            dir.join("src/types.ts"),
            "export interface Shape {\n  side: number;\n}\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("src/util.ts"),
            "export function id(x: number): number {\n  return x;\n}\n",
        )
        .unwrap();
        let adapter = Counted::default();
        let snapshot = adapter.import_repo(dir.to_str().unwrap()).unwrap();
        Self {
            dir,
            adapter,
            store: MemoryStore::init_with_root(snapshot, "main").0,
            engine: CommitEngine::new(1),
        }
    }

    fn begin(&mut self) -> TxId {
        self.engine
            .begin_tx(&mut self.store, "agent", "main")
            .unwrap()
    }

    /// A new top-level declaration with `body` in `src/util.ts`, as `create_symbol` builds it.
    fn declaration(&self, id: &str, body: &str) -> SymbolVersion {
        let snapshot = self
            .adapter
            .import_repo(self.dir.to_str().unwrap())
            .unwrap();
        let mut symbol = snapshot
            .live_symbols()
            .find(|(_, symbol)| symbol.display_name == "id")
            .map(|(_, symbol)| symbol.clone())
            .unwrap();
        let parsed = self.adapter.parse_symbol(body).unwrap();
        assert!(parsed.ok, "{body}: {parsed:?}");
        symbol.symbol_id = id.into();
        symbol.body = body.into();
        symbol.kind = parsed.kind.unwrap();
        symbol.namespace = parsed.namespace.unwrap();
        symbol.display_name = parsed.display_name.unwrap();
        symbol.visibility = parsed.visibility.unwrap_or_else(|| "private".into());
        symbol.contract = parsed.contract.unwrap_or_else(|| symbol.contract.clone());
        symbol.order_rank += 1;
        symbol.rehash();
        symbol
    }

    fn create(&mut self, tx: TxId, symbol: SymbolVersion) -> Result<(), CommitError> {
        self.engine
            .stage_create_symbol(&self.store, &self.adapter, tx, symbol, None)
            .map(drop)
    }
}

fn assert_denied(result: Result<impl std::fmt::Debug, CommitError>, body: &str) {
    match result {
        Err(CommitError::PolicyDenied(violation)) => {
            assert_eq!(violation.rule_id, RULE, "{body}: {violation:?}");
            assert_eq!(violation.code, "forbidden_import", "{body}: {violation:?}");
            assert_eq!(violation.path, "src/util.ts", "{body}: {violation:?}");
        }
        other => panic!("{body}: expected a forbid_import denial, got {other:?}"),
    }
}

#[test]
fn module_requests_name_every_import_form_and_skip_shadowed_require() {
    let fixture = Fixture::new("requests");
    for body in FORBIDDEN {
        let symbol = fixture.declaration("probe", body);
        assert_eq!(
            fixture.adapter.module_requests(&symbol),
            vec!["node:util".to_string()],
            "{body}"
        );
    }
    let local = fixture.declaration(
        "local",
        "export function load(require: (id: string) => unknown) {\n  return require('node:util');\n}",
    );
    assert_eq!(
        fixture.adapter.module_requests(&local),
        Vec::<String>::new()
    );
    let relative = fixture.declaration("relative", "import type { Shape } from './types';");
    assert_eq!(fixture.adapter.module_requests(&relative), vec!["./types"]);
}

#[test]
fn forbidden_typescript_imports_are_denied_at_stage_before_validation() {
    let mut fixture = Fixture::new("stage");
    fixture.engine.set_policy(policy());
    for (n, body) in FORBIDDEN.iter().enumerate() {
        let tx = fixture.begin();
        let symbol = fixture.declaration(&format!("sym_forbidden_{n}"), body);
        let before = fixture.adapter.validations();
        assert_denied(fixture.create(tx, symbol), body);
        assert_eq!(
            fixture.adapter.validations(),
            before,
            "{body}: a denied write must not run the advisory checker first"
        );
        let staged = fixture.engine.active_tx(tx).unwrap();
        assert!(staged.writes.is_empty(), "{body}: the denial rolls back");
    }
}

#[test]
fn forbidden_typescript_imports_are_denied_at_commit() {
    let mut fixture = Fixture::new("commit");
    for (n, body) in FORBIDDEN.iter().enumerate() {
        let tx = fixture.begin();
        fixture.engine.set_policy(RepoPolicy::default());
        let symbol = fixture.declaration(&format!("sym_forbidden_{n}"), body);
        fixture.create(tx, symbol).unwrap();
        fixture.engine.set_policy(policy());
        assert_denied(
            fixture
                .engine
                .commit(&mut fixture.store, &fixture.adapter, tx),
            body,
        );
        fixture.engine.abort(&mut fixture.store, tx).unwrap();
    }
}

#[test]
fn allowed_typescript_imports_still_stage_validate_and_commit() {
    let mut fixture = Fixture::new("allowed");
    fixture.engine.set_policy(policy());
    let tx = fixture.begin();
    let symbol = fixture.declaration("sym_allowed", "import type { Shape } from './types';");
    fixture.create(tx, symbol).unwrap();
    assert_eq!(
        fixture.adapter.validations(),
        1,
        "allowed writes still validate"
    );
    fixture
        .engine
        .commit(&mut fixture.store, &fixture.adapter, tx)
        .unwrap();
}
