//! Regression tests for issue #93: `run_tests` must reuse a STABLE per-slot workspace directory
//! and delta-sync it, so Cargo's absolute-path fingerprints (and therefore incremental builds)
//! survive consecutive runs. Driven through the public `McpServer` API over a `MemoryStore` and
//! a real `repo_root` on disk:
//!
//! 1. two consecutive runs on one slot report (and `pwd`) the exact same workspace path;
//! 2. files whose bytes did not change keep their exact original `mtime`;
//! 3. edited files get the new bytes, files deleted since the previous run (and strays the
//!    previous command left behind) are gone, and `repo_root` is never mutated;
//! 4. concurrent runs on `slot-0` and `slot-1` run side by side in disjoint directories.

#![cfg(unix)]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "test-crate helpers (not only #[test] fns) abort on setup failure by design; \
              clippy.toml's allow-*-in-tests only covers #[test]/#[cfg(test)] items"
)]

use sace_engine::{CompatClass, LanguageAdapter, MemoryStore, SoundnessMode};
use sace_mcp::test_runner::RunTestsCall;
use sace_mcp::{McpServer, ToolRequest, ToolResponse};
use sace_model::{
    Container, ContainerId, Contract, Diagnostic, ProjectedContainer, Snapshot, SymbolId,
    SymbolVersion,
};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// Coarser than any filesystem timestamp granularity: a file rewritten after this pause always
/// gets a different `mtime` than the one recorded before it.
const MTIME_TICK: Duration = Duration::from_millis(1_100);

/// `(container_id, symbol_id, path, body)` of the imported snapshot. `repo_root` holds exactly
/// their projection (`body` + newline) plus non-source files.
const SOURCES: [(&str, &str, &str, &str); 4] = [
    ("ctr_keep", "sym_keep", "src/keep.mock", "fn keep() {}"),
    ("ctr_edit", "sym_edit", "src/edit.mock", "fn edit() { 1 }"),
    ("ctr_gone", "sym_gone", "src/gone.mock", "fn gone() {}"),
    (
        "ctr_adapter",
        "sym_adapter",
        "adapters/ts/src/index.mock",
        "fn adapter() { 1 }",
    ),
];

/// Accept-everything adapter that projects a container as its live members' bodies, one per
/// line, at the container's path.
#[derive(Debug)]
struct LineAdapter;

impl LanguageAdapter for LineAdapter {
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
        snapshot: &Snapshot,
        container_id: &ContainerId,
    ) -> Result<ProjectedContainer, String> {
        let ctr = snapshot
            .containers
            .get(container_id)
            .ok_or_else(|| format!("unknown container {container_id}"))?;
        let mut text = String::new();
        for sid in &ctr.members {
            if let Some(sym) = snapshot.symbols.get(sid).filter(|s| s.alive) {
                text.push_str(&sym.body);
                text.push('\n');
            }
        }
        Ok(ProjectedContainer {
            files: BTreeMap::from([(ctr.path_meta.clone(), text)]),
            maps: BTreeMap::new(),
        })
    }
}

fn symbol(id: &str, container: &str, body: &str) -> SymbolVersion {
    let mut sv = SymbolVersion {
        symbol_id: id.into(),
        alive: true,
        language: "mock".into(),
        kind: "function".into(),
        display_name: id.trim_start_matches("sym_").into(),
        namespace: "value".into(),
        container_id: container.into(),
        parent_id: None,
        visibility: "exported".into(),
        body: body.into(),
        doc: String::new(),
        contract: Contract::new("mock", body.to_string()),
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

fn put(root: &Path, rel: &str, text: &str) {
    let path = root.join(rel);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

/// One non-directory entry of a tree: a regular file's bytes and `mtime`, or a symlink's target
/// (`mtime: None`: Cargo follows links, so only the target matters).
#[derive(Debug, Clone, PartialEq, Eq)]
struct Entry {
    bytes: Vec<u8>,
    mtime: Option<SystemTime>,
}

/// Every non-directory entry under `dir` by relative path, never following symlinks.
fn tree(dir: &Path) -> BTreeMap<String, Entry> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<String, Entry>) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let meta = fs::symlink_metadata(&path).unwrap();
            if meta.is_dir() {
                walk(root, &path, out);
                continue;
            }
            let rel = path
                .strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .into_owned();
            let entry = if meta.file_type().is_symlink() {
                Entry {
                    bytes: fs::read_link(&path)
                        .unwrap()
                        .to_string_lossy()
                        .into_owned()
                        .into_bytes(),
                    mtime: None,
                }
            } else {
                Entry {
                    bytes: fs::read(&path).unwrap(),
                    mtime: Some(meta.modified().unwrap()),
                }
            };
            out.insert(rel, entry);
        }
    }
    let mut out = BTreeMap::new();
    walk(dir, dir, &mut out);
    out
}

/// Both paths exist and name the same directory (macOS `/var` vs `/private/var` aside).
fn same_path(a: &Path, b: &Path) -> bool {
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

fn workspace_of(report: &Value) -> PathBuf {
    PathBuf::from(report["workspace"].as_str().unwrap())
}

/// The report of a slotted `run_tests` call that must have succeeded IN its slot: a run that fell
/// back to an ephemeral workspace (no `workspace_sync`) fails here with the planner's reason.
fn passed(resp: ToolResponse) -> Value {
    assert!(resp.ok, "{}", resp.result);
    assert_eq!(resp.result["passed"], json!(true), "{}", resp.result);
    assert!(
        resp.result["workspace_sync"].is_object(),
        "ran outside its workspace slot: {}",
        resp.result["projection_note"]
    );
    resp.result
}

/// An imported `main` (`SOURCES`) over a real `repo_root`, plus a per-test scratch `base` holding
/// `repo/`, the slot workspaces and rendezvous files (removed on drop).
struct Fixture {
    base: PathBuf,
    repo: PathBuf,
    server: McpServer,
    store: MemoryStore,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.base);
    }
}

impl Fixture {
    fn new(name: &str) -> Self {
        let base = std::env::temp_dir()
            .join("sace-run-tests-stable-slots")
            .join(format!("{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let base = fs::canonicalize(&base).unwrap();
        let repo = base.join("repo");
        let mut symbols = BTreeMap::new();
        let mut containers = BTreeMap::new();
        for (cid, sid, path, body) in SOURCES {
            put(&repo, path, &format!("{body}\n"));
            symbols.insert(sid.into(), symbol(sid, cid, body));
            let mut ctr = Container::new(cid, "mock", "module", path, false);
            ctr.members = vec![sid.into()];
            ctr.rehash();
            containers.insert(cid.into(), ctr);
        }
        put(&repo, "src/notes.txt", "untouched non-source sibling\n");
        put(&repo, "docs/readme.md", "# docs\n");
        let (store, _root) =
            MemoryStore::init_with_root(Snapshot::from_maps(symbols, containers), "main");
        let server = McpServer::new(2, 10).with_repo_root(repo.clone());
        Self {
            base,
            repo,
            server,
            store,
        }
    }

    /// The stable workspace directory of test slot `index`.
    fn slot(&self, index: usize) -> PathBuf {
        self.base.join(format!("slot-{index}"))
    }

    fn call(&mut self, tool: &str, params: Value) -> ToolResponse {
        let req = ToolRequest {
            session_id: "s".into(),
            tool: tool.into(),
            params,
        };
        self.server.handle(&mut self.store, &LineAdapter, &req)
    }

    /// Commit to `main`: `sym_edit` gets a new body, `ctr_gone` (and so its file) is deleted.
    fn edit_and_delete(&mut self) {
        let tx = self.call("begin_tx", json!({})).result["tx_id"]
            .as_u64()
            .unwrap();
        let w = self.call(
            "write_symbol",
            json!({ "tx_id": tx, "symbol_id": "sym_edit", "body": "fn edit() { 2 }" }),
        );
        assert!(w.ok, "{}", w.result);
        let d = self.call(
            "delete_container",
            json!({ "tx_id": tx, "container_id": "ctr_gone", "cascade_symbols": true }),
        );
        assert!(d.ok, "{}", d.result);
        let c = self.call("commit", json!({ "tx_id": tx, "message": "edit + delete" }));
        assert!(c.ok, "{}", c.result);
    }

    /// Phase A of `run_tests { command: sh -c script }` on `main`, bound to workspace `slot`.
    fn prepare(&mut self, slot: &Path, script: &str) -> RunTestsCall {
        let params = json!({ "command": "sh", "args": ["-c", script], "timeout_ms": 60_000 });
        self.server
            .begin_run_tests(&mut self.store, "s", &params)
            .with_workspace_slot(slot)
    }

    /// A full `run_tests` on `slot` that must pass; returns its report.
    fn run(&mut self, slot: &Path, script: &str) -> Value {
        passed(self.prepare(slot, script).finish(&LineAdapter))
    }
}

/// A command that marks its own workspace, then blocks (bounded, exit 7 after ~60 s) until
/// `other` has started too, so both runs are provably live at once, and checks it never sees
/// `other`'s marker. Records its `pwd` in `sync`.
fn rendezvous(sync: &Path, me: &str, other: &str) -> String {
    let s = sync.display();
    format!(
        "set -e; echo {me} > marker-{me}; touch '{s}/started-{me}'; i=0; \
         while [ ! -f '{s}/started-{other}' ]; do i=$((i+1)); [ $i -gt 1200 ] && exit 7; \
         sleep 0.05; done; test -f marker-{me}; test ! -e marker-{other}; \
         pwd -P > '{s}/pwd-{me}'; cat src/keep.mock"
    )
}

#[test]
fn consecutive_runs_on_one_slot_reuse_the_exact_same_workspace_path() {
    let mut fx = Fixture::new("same-path");
    let slot = fx.slot(0);
    let first = fx.run(&slot, "pwd -P; cat src/keep.mock");
    let second = fx.run(&slot, "pwd -P; cat src/keep.mock");
    let (a, b) = (workspace_of(&first), workspace_of(&second));
    assert_eq!(a, b, "the second run moved to a new workspace path");
    assert!(
        same_path(&a, &slot),
        "{} is not slot-0 {}",
        a.display(),
        slot.display()
    );
    for report in [&first, &second] {
        let stdout = report["stdout"].as_str().unwrap();
        let pwd = stdout.lines().next().unwrap();
        assert!(same_path(Path::new(pwd), &slot), "command ran in {pwd}");
        assert!(stdout.contains("fn keep() {}"), "{stdout}");
    }
    assert!(
        slot.join("src/keep.mock").is_file(),
        "the slot workspace must survive the run to be reused"
    );
}

#[test]
fn unchanged_files_keep_their_exact_mtime_across_consecutive_runs() {
    let mut fx = Fixture::new("mtime");
    let slot = fx.slot(0);
    fx.run(&slot, "cat src/keep.mock src/notes.txt");
    let before = tree(&slot);
    for rel in ["src/keep.mock", "src/notes.txt", "src/edit.mock"] {
        assert!(
            before.contains_key(rel),
            "{rel} missing from the slot: {:?}",
            before.keys()
        );
    }
    std::thread::sleep(MTIME_TICK);
    fx.edit_and_delete();
    fx.run(&slot, "cat src/keep.mock src/edit.mock");
    let after = tree(&slot);
    // A projected source file and a copied non-source sibling, both byte-identical: untouched.
    for rel in ["src/keep.mock", "src/notes.txt"] {
        assert_eq!(
            after.get(rel),
            before.get(rel),
            "{rel} was rewritten: Cargo would see a new mtime and rebuild"
        );
    }
    assert_eq!(after["src/edit.mock"].bytes, b"fn edit() { 2 }\n".to_vec());
    // A third, identical run rewrites nothing at all.
    std::thread::sleep(MTIME_TICK);
    fx.run(&slot, "cat src/keep.mock src/edit.mock");
    assert_eq!(tree(&slot), after, "an identical re-run rewrote slot files");
}

#[test]
fn edits_land_deleted_files_vanish_and_repo_root_is_never_mutated() {
    let mut fx = Fixture::new("delta-sync");
    let slot = fx.slot(0);
    let repo_before = tree(&fx.repo);
    // Run 1 sees the imported files and leaves a stray artifact behind.
    fx.run(
        &slot,
        "set -e; grep -qxF 'fn edit() { 1 }' src/edit.mock; test -f src/gone.mock; \
         echo stray > src/stray-artifact.txt",
    );
    assert!(slot.join("src/gone.mock").is_file());
    fx.edit_and_delete();
    let second = fx.run(
        &slot,
        "set -e; cat src/edit.mock; test ! -e src/gone.mock; \
         test ! -e src/stray-artifact.txt; echo SYNCED",
    );
    let stdout = second["stdout"].as_str().unwrap();
    assert!(
        stdout.contains("fn edit() { 2 }") && stdout.contains("SYNCED"),
        "{stdout}"
    );
    assert_eq!(
        fs::read_to_string(slot.join("src/edit.mock")).unwrap(),
        "fn edit() { 2 }\n"
    );
    for gone in ["src/gone.mock", "src/stray-artifact.txt"] {
        assert!(
            fs::symlink_metadata(slot.join(gone)).is_err(),
            "{gone} survived into the next run's workspace"
        );
    }
    // repo_root: every byte and every mtime exactly as before both runs.
    assert_eq!(tree(&fx.repo), repo_before, "run_tests mutated repo_root");
    assert_eq!(
        fs::read_to_string(fx.repo.join("src/edit.mock")).unwrap(),
        "fn edit() { 1 }\n"
    );
    assert!(fx.repo.join("src/gone.mock").is_file());
}

#[test]
fn concurrent_runs_on_slot_0_and_slot_1_stay_isolated() {
    let mut fx = Fixture::new("concurrent");
    let (slot0, slot1) = (fx.slot(0), fx.slot(1));
    let sync = fx.base.join("rendezvous");
    fs::create_dir_all(&sync).unwrap();
    let repo_before = tree(&fx.repo);
    let a = fx.prepare(&slot0, &rendezvous(&sync, "a", "b"));
    let b = fx.prepare(&slot1, &rendezvous(&sync, "b", "a"));
    let (ra, rb) = std::thread::scope(|s| {
        let ta = s.spawn(|| a.finish(&LineAdapter));
        let tb = s.spawn(|| b.finish(&LineAdapter));
        (ta.join().unwrap(), tb.join().unwrap())
    });
    let (ra, rb) = (passed(ra), passed(rb));
    let (wa, wb) = (workspace_of(&ra), workspace_of(&rb));
    assert!(same_path(&wa, &slot0), "slot-0 ran in {}", wa.display());
    assert!(same_path(&wb, &slot1), "slot-1 ran in {}", wb.display());
    let (ca, cb) = (
        fs::canonicalize(&wa).unwrap(),
        fs::canonicalize(&wb).unwrap(),
    );
    assert!(
        !ca.starts_with(&cb) && !cb.starts_with(&ca),
        "slot dirs overlap: {} / {}",
        ca.display(),
        cb.display()
    );
    for (me, slot) in [("a", &slot0), ("b", &slot1)] {
        let pwd = fs::read_to_string(sync.join(format!("pwd-{me}"))).unwrap();
        assert!(same_path(Path::new(pwd.trim()), slot), "{me} ran in {pwd}");
        for (_, _, path, body) in SOURCES {
            assert_eq!(
                fs::read_to_string(slot.join(path)).unwrap(),
                format!("{body}\n")
            );
        }
    }
    // Each slot stays its own: the next slot-1 run reuses slot-1 and never sees slot-0's files.
    let again = fx.run(&slot1, "set -e; test ! -e marker-a; pwd -P");
    assert!(same_path(&workspace_of(&again), &slot1));
    assert_eq!(tree(&fx.repo), repo_before, "run_tests mutated repo_root");
}

#[test]
fn delta_copies_prebuilt_outputs_of_an_untouched_package() {
    let mut fx = Fixture::new("prebuilt-artifacts");
    put(&fx.repo, "adapters/ts/package.json", "{}\n");
    put(&fx.repo, "adapters/ts/dist/index.js", "prebuilt\n");
    put(
        &fx.repo,
        "adapters/ts/dist/lib/dependency.js",
        "dependency\n",
    );
    std::os::unix::fs::symlink(
        "../../../src/keep.mock",
        fx.repo.join("adapters/ts/dist/escape"),
    )
    .unwrap();
    let before = tree(&fx.repo);
    let params = json!({
        "projection": "delta",
        "command": "sh",
        "args": ["-ec", "grep -qx prebuilt adapters/ts/dist/index.js; \
            test ! -L adapters/ts; test ! -L adapters/ts/dist; \
            grep -qx dependency adapters/ts/dist/lib/dependency.js; \
            test ! -L adapters/ts/dist/escape; \
            printf replaced > adapters/ts/dist/index.js; \
            rm adapters/ts/dist/lib/dependency.js; \
            printf fresh > adapters/ts/dist/generated.js"]
    });

    // Exercise both a package that would be one symlink and a package whose source is
    // mirrored because a root package edit widened the overlay.
    let run = fx.call("run_tests", params.clone());
    assert!(run.ok, "{}", run.result);
    assert_eq!(run.result["passed"], true, "{}", run.result);
    assert_eq!(run.result["projection_mode"], "delta");
    assert_eq!(tree(&fx.repo), before, "run_tests mutated repo_root");

    fx.edit_and_delete();
    let run = fx.call("run_tests", params);
    assert!(run.ok, "{}", run.result);
    assert_eq!(run.result["passed"], true, "{}", run.result);
    assert_eq!(run.result["projection_mode"], "delta");
    assert_eq!(tree(&fx.repo), before, "run_tests mutated repo_root");
}

#[test]
fn delta_drops_prebuilt_outputs_when_the_package_is_touched() {
    let mut fx = Fixture::new("stale-artifacts");
    put(&fx.repo, "adapters/ts/package.json", "{}\n");
    put(&fx.repo, "adapters/ts/dist/index.js", "prebuilt\n");
    put(&fx.repo, "adapters/ts/shared/bundle.js", "shared\n");
    std::os::unix::fs::symlink("shared", fx.repo.join("adapters/ts/build")).unwrap();
    let before = tree(&fx.repo);
    let slot = fx.slot(0);
    let mut params = json!({
        "projection": "delta",
        "command": "sh",
        "args": ["-ec", "grep -qx prebuilt adapters/ts/dist/index.js; \
            test ! -L adapters/ts; test ! -L adapters/ts/build"]
    });
    let first = fx
        .server
        .begin_run_tests(&mut fx.store, "s", &params)
        .with_workspace_slot(&slot)
        .finish(&LineAdapter);
    assert_eq!(passed(first)["projection_mode"], "delta");

    let tx = fx.call("begin_tx", json!({})).result["tx_id"]
        .as_u64()
        .unwrap();
    let write = fx.call(
        "write_symbol",
        json!({ "tx_id": tx, "symbol_id": "sym_adapter", "body": "fn adapter() { 2 }" }),
    );
    assert!(write.ok, "{}", write.result);
    params["tx_id"] = json!(tx);
    params["args"] = json!([
        "-ec",
        "test ! -e adapters/ts/dist; \
        test ! -L adapters/ts/build; test ! -e adapters/ts/build; \
        grep -qxF 'fn adapter() { 2 }' adapters/ts/src/index.mock; \
        mkdir adapters/ts/dist adapters/ts/build; \
        printf rebuilt > adapters/ts/dist/index.js; \
        printf rebuilt > adapters/ts/build/bundle.js"
    ]);
    let second = fx
        .server
        .begin_run_tests(&mut fx.store, "s", &params)
        .with_workspace_slot(&slot)
        .finish(&LineAdapter);
    assert_eq!(passed(second)["projection_mode"], "delta");
    assert_eq!(tree(&fx.repo), before, "run_tests mutated repo_root");
}

#[test]
fn delta_omits_an_oversized_prebuilt_output_tree_without_linking_it() {
    let mut fx = Fixture::new("oversized-artifacts");
    put(&fx.repo, "adapters/ts/package.json", "{}\n");
    put(&fx.repo, "adapters/ts/dist/index.js", "prebuilt\n");
    let large = fx.repo.join("adapters/ts/dist/large.bin");
    fs::File::create(&large)
        .unwrap()
        .set_len(sace_mcp::test_runner::COPY_MAX_BYTES + 1)
        .unwrap();
    let before = tree(&fx.repo);

    let run = fx.call(
        "run_tests",
        json!({
            "projection": "delta",
            "command": "sh",
            "args": ["-ec", "test ! -e adapters/ts/dist; test ! -L adapters/ts/dist; \
                mkdir adapters/ts/dist; printf built > adapters/ts/dist/index.js"]
        }),
    );
    assert!(run.ok, "{}", run.result);
    assert_eq!(run.result["passed"], true, "{}", run.result);
    assert_eq!(run.result["projection_mode"], "delta");
    assert_eq!(tree(&fx.repo), before, "run_tests mutated repo_root");
}
