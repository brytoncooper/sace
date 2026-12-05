//! Issue #137: Snapshot-only validation invariant and divergent-disk parity harness across the
//! built-in Rust (`sace-adapter-rs`), TypeScript (`sace-adapter-ts`), and Python
//! (`sace-adapter-py`) adapters.
//!
//! For each language, the harness imports a real project into a delta-capable `SqliteStore`,
//! records the matching-disk validation baseline (valid edit, invalid edit, comment-only edit),
//! and then deliberately diverges `repo_root` on disk with:
//!   (a) a corrupted/stale tracked source file,
//!   (b) a missing or corrupted tracked manifest/config (`Cargo.toml`, `tsconfig.json`, `pyproject.toml`),
//!   (c) an extra untracked broken source file sitting in `repo_root`.
//! Validation verdicts on the diverged disk must match the baseline identically.

use sace_adapter_config::ConfigAdapter;
use sace_adapter_py::PyAdapter;
use sace_adapter_rs::RustAdapter;
use sace_adapter_ts::TsAdapter;
use sace_engine::{CommitEngine, CommitError, LanguageAdapter, ObjectStore, RouterAdapter};
use sace_model::{Commit, Snapshot, SymbolId};
use sace_store_sqlite::SqliteStore;
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

/// Temporary directory cleaned up on drop.
struct TempWorkspace(PathBuf);

impl TempWorkspace {
    fn new(tag: &str) -> Self {
        let dir =
            std::env::temp_dir().join(format!("sace_divergent_{tag}_{}", crate::unique_suffix()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempWorkspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn write_tree(root: &Path, files: &[(&str, &str)]) {
    for (rel, contents) in files {
        let dest = root.join(rel);
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(dest, contents).unwrap();
    }
}

fn find_symbol(snap: &Snapshot, language: &str, name: &str) -> SymbolId {
    snap.live_symbols()
        .find(|(_, sv)| sv.language == language && sv.display_name == name)
        .map_or_else(
            || panic!("symbol `{name}` ({language}) not found"),
            |(id, _)| id.clone(),
        )
}

/// Outcome summary of a single transaction commit attempt for baseline-vs-diverged comparison.
#[derive(Debug, PartialEq, Eq)]
enum Verdict {
    Committed,
    ValidationFailed {
        symbols: BTreeSet<SymbolId>,
        messages: Vec<String>,
    },
}

/// Reusable divergent-disk scenario specification for a built-in adapter.
struct DivergentDiskScenario {
    language: &'static str,
    target_symbol_name: &'static str,
    valid_body: &'static str,
    invalid_body: &'static str,
    comment_only_body: &'static str,
    expected_error_marker: &'static str,
}

fn run_single_edit(
    root_snapshot: &Snapshot,
    adapter: &dyn LanguageAdapter,
    symbol_id: &SymbolId,
    new_body: &str,
) -> Verdict {
    let mut store = SqliteStore::open_in_memory(8).unwrap();
    store.ensure_root(root_snapshot.clone(), "main").unwrap();
    let mut engine = CommitEngine::new(1);
    let tx = engine
        .begin_tx(&mut store, "divergent-harness", "main")
        .unwrap();
    let mut sv = root_snapshot.symbols[symbol_id].clone();
    sv.body = new_body.to_string();
    sv.rehash();
    engine
        .stage_write(&store, adapter, tx, sv, BTreeSet::new())
        .unwrap();
    match engine.commit(&mut store, adapter, tx) {
        Ok(_) => Verdict::Committed,
        Err(CommitError::ValidationFailed(diags)) => {
            let symbols = diags.iter().map(|d| d.symbol_id.clone()).collect();
            let messages = diags.into_iter().map(|d| d.message).collect();
            Verdict::ValidationFailed { symbols, messages }
        }
        Err(other) => panic!("unexpected commit error: {other:?}"),
    }
}

/// Run the full baseline-vs-diverged parity matrix (valid, invalid, comment-only edits) on
/// `adapter`, applying `diverge_disk(repo_root)` between the matching-disk baseline and the
/// diverged-disk checks.
fn assert_divergent_disk_parity(
    repo_root: &Path,
    adapter: &dyn LanguageAdapter,
    root_snapshot: &Snapshot,
    scenario: &DivergentDiskScenario,
    diverge_disk: impl FnOnce(&Path),
) {
    let target = find_symbol(
        root_snapshot,
        scenario.language,
        scenario.target_symbol_name,
    );

    // 1. Matching-disk baseline.
    let base_valid = run_single_edit(root_snapshot, adapter, &target, scenario.valid_body);
    assert_eq!(
        base_valid,
        Verdict::Committed,
        "{}: baseline valid edit must pass",
        scenario.language
    );

    let base_comment = run_single_edit(root_snapshot, adapter, &target, scenario.comment_only_body);
    assert_eq!(
        base_comment,
        Verdict::Committed,
        "{}: baseline comment-only edit must pass with zero false diagnostics",
        scenario.language
    );

    let base_invalid = run_single_edit(root_snapshot, adapter, &target, scenario.invalid_body);
    let Verdict::ValidationFailed {
        symbols: base_syms,
        messages: base_msgs,
    } = &base_invalid
    else {
        panic!(
            "{}: baseline invalid edit must fail validation",
            scenario.language
        );
    };
    assert!(
        base_syms.contains(&target),
        "{}: baseline diagnostic must attribute to `{target}`: {base_invalid:?}",
        scenario.language
    );
    assert!(
        base_msgs.iter().any(|m| {
            m.to_ascii_lowercase()
                .contains(&scenario.expected_error_marker.to_ascii_lowercase())
        }),
        "{}: baseline diagnostic missing `{}`: {base_msgs:?}",
        scenario.language,
        scenario.expected_error_marker
    );

    // 2. Deliberately diverge `repo_root` on disk.
    diverge_disk(repo_root);

    // 3. Re-run the exact same edits on the diverged disk; verdicts must match the baseline.
    let div_valid = run_single_edit(root_snapshot, adapter, &target, scenario.valid_body);
    assert_eq!(
        div_valid,
        Verdict::Committed,
        "{}: diverged-disk valid edit must match baseline and pass",
        scenario.language
    );

    let div_comment = run_single_edit(root_snapshot, adapter, &target, scenario.comment_only_body);
    assert_eq!(
        div_comment,
        Verdict::Committed,
        "{}: diverged-disk comment-only edit must pass with zero false diagnostics",
        scenario.language
    );

    let div_invalid = run_single_edit(root_snapshot, adapter, &target, scenario.invalid_body);
    let Verdict::ValidationFailed {
        symbols: div_syms,
        messages: div_msgs,
    } = &div_invalid
    else {
        panic!(
            "{}: diverged-disk invalid edit must fail validation like baseline",
            scenario.language
        );
    };
    assert_eq!(
        div_syms, base_syms,
        "{}: diverged-disk attributed symbols must match baseline",
        scenario.language
    );
    assert!(
        div_msgs.iter().any(|m| {
            m.to_ascii_lowercase()
                .contains(&scenario.expected_error_marker.to_ascii_lowercase())
        }),
        "{}: diverged-disk diagnostic class must match baseline `{}`: {div_msgs:?}",
        scenario.language,
        scenario.expected_error_marker
    );
}

#[test]
fn rust_builtin_divergent_disk_matches_baseline() {
    let ws = TempWorkspace::new("rs");
    let repo = ws.path().join("repo");
    let scratch = ws.path().join("scratch");
    let target_dir = ws.path().join("target");
    write_tree(
        &repo,
        &[
            (
                "Cargo.toml",
                "[package]\nname = \"divergent_demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
            ),
            (
                "src/lib.rs",
                "pub mod helper;\n\npub fn compute(x: u32) -> u32 {\n    helper::double(x)\n}\n",
            ),
            (
                "src/helper.rs",
                "pub fn double(v: u32) -> u32 {\n    v * 2\n}\n",
            ),
        ],
    );

    let adapter = RouterAdapter::new()
        .with(
            "rust",
            Box::new(RustAdapter::new(
                Some(&repo),
                Some(scratch),
                Some(target_dir),
            )),
        )
        .with("config", Box::new(ConfigAdapter::new()));
    let root_snapshot = adapter.import_repo(repo.to_str().unwrap()).unwrap();

    let scenario = DivergentDiskScenario {
        language: "rust",
        target_symbol_name: "compute",
        valid_body: "pub fn compute(x: u32) -> u32 {\n    helper::double(x) + 1\n}",
        invalid_body: "pub fn compute(x: u32) -> u32 {\n    \"not-a-u32\"\n}",
        comment_only_body: "pub fn compute(x: u32) -> u32 {\n    // comment-only edit\n    helper::double(x)\n}",
        expected_error_marker: "E0308",
    };

    assert_divergent_disk_parity(&repo, &adapter, &root_snapshot, &scenario, |disk| {
        // (a) Corrupt tracked source file on disk.
        fs::write(disk.join("src/helper.rs"), "pub fn double( BROKEN {{{{").unwrap();
        // (b) Corrupt tracked Cargo.toml on disk.
        fs::write(disk.join("Cargo.toml"), "CORRUPTED TOML {{{{").unwrap();
        // (c) Drop an extra untracked broken Rust binary target on disk.
        fs::create_dir_all(disk.join("src/bin")).unwrap();
        fs::write(
            disk.join("src/bin/untracked_broken.rs"),
            "fn main() { let x: u32 = \"broken\"; }\n",
        )
        .unwrap();
    });

    // Also verify missing tracked Cargo.toml on disk still matches baseline.
    fs::remove_file(repo.join("Cargo.toml")).unwrap();
    let target = find_symbol(&root_snapshot, "rust", "compute");
    assert_eq!(
        run_single_edit(&root_snapshot, &adapter, &target, scenario.valid_body),
        Verdict::Committed,
        "rust: missing on-disk Cargo.toml must still validate from snapshot"
    );
}

#[test]
fn typescript_builtin_divergent_disk_matches_baseline() {
    let ws = TempWorkspace::new("ts");
    let repo = ws.path().join("repo");
    write_tree(
        &repo,
        &[
            (
                "tsconfig.json",
                r#"{"compilerOptions":{"strict":true,"target":"ES2022","module":"ESNext","moduleResolution":"Bundler","noEmit":true},"include":["src"]}"#,
            ),
            (
                "src/dep.ts",
                "export function double(value: number): number {\n    return value * 2;\n}\n",
            ),
            (
                "src/app.ts",
                "import { double } from './dep';\n\nexport function compute(x: number): number {\n    return double(x);\n}\n",
            ),
        ],
    );

    // Expose host-installed `node_modules` (contains pinned `tsgo` / `tsc`) via symlink.
    let host_modules = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../adapters/ts/node_modules");
    if host_modules.is_dir() {
        crate::symlink(&host_modules, repo.join("node_modules"));
    }

    let adapter = RouterAdapter::new()
        .with(
            "typescript",
            Box::new(TsAdapter::with_repo_root(repo.clone())),
        )
        .with("config", Box::new(ConfigAdapter::new()));
    let root_snapshot = adapter
        .import_files(
            repo.to_str().unwrap(),
            &[
                "tsconfig.json".into(),
                "src/dep.ts".into(),
                "src/app.ts".into(),
            ],
        )
        .unwrap();

    let scenario = DivergentDiskScenario {
        language: "typescript",
        target_symbol_name: "compute",
        valid_body: "export function compute(x: number): number {\n    return double(x) + 1;\n}",
        invalid_body: "export function compute(x: number): number {\n    return 'not-a-number';\n}",
        comment_only_body: "export function compute(x: number): number {\n    // comment-only edit\n    return double(x);\n}",
        expected_error_marker: "TS2322",
    };

    assert_divergent_disk_parity(&repo, &adapter, &root_snapshot, &scenario, |disk| {
        // (a) Corrupt tracked source file on disk.
        fs::write(
            disk.join("src/dep.ts"),
            "export const double: string = 'stale';\n",
        )
        .unwrap();
        // (b) Corrupt tracked tsconfig.json on disk.
        fs::write(disk.join("tsconfig.json"), "{ invalid json").unwrap();
        // (c) Drop an extra untracked broken TS file on disk (declaring a colliding global).
        fs::write(
            disk.join("src/untracked_broken.ts"),
            "function compute(): void {}\nconst broken: number = {{{;\n",
        )
        .unwrap();
    });

    // Also verify missing tracked tsconfig.json on disk still matches baseline.
    fs::remove_file(repo.join("tsconfig.json")).unwrap();
    let target = find_symbol(&root_snapshot, "typescript", "compute");
    assert_eq!(
        run_single_edit(&root_snapshot, &adapter, &target, scenario.valid_body),
        Verdict::Committed,
        "typescript: missing on-disk tsconfig.json must still validate from snapshot"
    );
}

#[test]
fn python_builtin_divergent_disk_matches_baseline() {
    let ws = TempWorkspace::new("py");
    let repo = ws.path().join("repo");
    write_tree(
        &repo,
        &[
            (
                "pyproject.toml",
                "[project]\nname = \"divergent-py\"\nversion = \"0.1.0\"\n",
            ),
            ("pkg/__init__.py", "from .helper import double\n"),
            (
                "pkg/helper.py",
                "def double(v: int) -> int:\n    return v * 2\n",
            ),
            (
                "pkg/app.py",
                "from .helper import double\n\n\ndef compute(x: int) -> int:\n    return double(x)\n",
            ),
        ],
    );

    // Install a deterministic host `.venv` pyright-protocol checker on Unix so the test
    // exercises BOTH host `.venv` toolchain/env discovery AND full snapshot-only isolation
    // without depending on external Python type-checker availability.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let venv_bin = repo.join(".venv/bin");
        fs::create_dir_all(&venv_bin).unwrap();
        let checker = venv_bin.join("pyright");
        fs::write(
            &checker,
            r#"#!/usr/bin/env python3
import json, os, sys

# Assert the isolated scratch workspace contains ONLY snapshot files, never untracked disk files.
if os.path.exists("pkg/untracked_broken.py"):
    print(json.dumps({"generalDiagnostics": [{
        "file": "pkg/app.py",
        "severity": "error",
        "message": "LEAKED untracked_broken.py into scratch workspace",
        "range": {"start": {"line": 3, "character": 0}}
    }]}))
    sys.exit(1)

with open("pyproject.toml", "r", encoding="utf-8") as f:
    if 'name = "divergent-py"' not in f.read():
        print(json.dumps({"generalDiagnostics": [{
            "file": "pkg/app.py",
            "severity": "error",
            "message": "CORRUPTED pyproject.toml leaked from disk",
            "range": {"start": {"line": 3, "character": 0}}
        }]}))
        sys.exit(1)

with open("pkg/helper.py", "r", encoding="utf-8") as f:
    if "def double(v: int) -> int:" not in f.read():
        print(json.dumps({"generalDiagnostics": [{
            "file": "pkg/app.py",
            "severity": "error",
            "message": "CORRUPTED pkg/helper.py leaked from disk",
            "range": {"start": {"line": 3, "character": 0}}
        }]}))
        sys.exit(1)

diags = []
for arg in sys.argv[1:]:
    if arg.startswith("-"):
        continue
    with open(arg, "r", encoding="utf-8") as f:
        for idx, line in enumerate(f):
            if '"not-an-int"' in line:
                diags.append({
                    "file": arg,
                    "severity": "error",
                    "message": "TypeError: cannot return str where int is expected",
                    "range": {"start": {"line": idx, "character": 4}}
                })
print(json.dumps({"generalDiagnostics": diags}))
sys.exit(1 if diags else 0)
"#,
        )
        .unwrap();
        fs::set_permissions(&checker, fs::Permissions::from_mode(0o755)).unwrap();
    }

    let adapter = RouterAdapter::new()
        .with("python", Box::new(PyAdapter::with_repo_root(repo.clone())))
        .with("config", Box::new(ConfigAdapter::new()));
    let root_snapshot = adapter.import_repo(repo.to_str().unwrap()).unwrap();

    let (invalid_body, expected_error_marker) = if cfg!(unix) {
        (
            "def compute(x: int) -> int:\n    return \"not-an-int\"",
            "typeerror",
        )
    } else {
        ("def compute(x: int) -> int:\n    return @", "unexpected")
    };

    let scenario = DivergentDiskScenario {
        language: "python",
        target_symbol_name: "compute",
        valid_body: "def compute(x: int) -> int:\n    return double(x) + 1",
        invalid_body,
        comment_only_body: "def compute(x: int) -> int:\n    # comment-only edit\n    return double(x)",
        expected_error_marker,
    };

    assert_divergent_disk_parity(&repo, &adapter, &root_snapshot, &scenario, |disk| {
        // (a) Corrupt tracked source file on disk.
        fs::write(disk.join("pkg/helper.py"), "def double( BROKEN :").unwrap();
        // (b) Corrupt tracked pyproject.toml on disk.
        fs::write(disk.join("pyproject.toml"), "CORRUPTED TOML {{{{").unwrap();
        // (c) Drop an extra untracked broken Python source file on disk.
        fs::write(disk.join("pkg/untracked_broken.py"), "def bad(:\n").unwrap();
    });

    // Also verify missing tracked pyproject.toml on disk still matches baseline.
    fs::remove_file(repo.join("pyproject.toml")).unwrap();
    let target = find_symbol(&root_snapshot, "python", "compute");
    assert_eq!(
        run_single_edit(&root_snapshot, &adapter, &target, scenario.valid_body),
        Verdict::Committed,
        "python: missing on-disk pyproject.toml must still validate from snapshot"
    );
}

#[test]
fn sqlite_delta_drift_past_256_commits_never_drops_snapshot_only_modules() {
    let ws = TempWorkspace::new("rs_256_hops");
    let repo = ws.path().join("repo");
    let scratch = ws.path().join("scratch");
    let target_dir = ws.path().join("target");
    write_tree(
        &repo,
        &[
            (
                "Cargo.toml",
                "[package]\nname = \"drift_hops\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
            ),
            (
                "src/lib.rs",
                "pub mod leaf;\n\npub fn root_fn() -> u32 {\n    leaf::val()\n}\n",
            ),
            ("src/leaf.rs", "pub fn val() -> u32 {\n    1\n}\n"),
        ],
    );

    let adapter = RouterAdapter::new()
        .with(
            "rust",
            Box::new(RustAdapter::new(
                Some(&repo),
                Some(scratch),
                Some(target_dir),
            )),
        )
        .with("config", Box::new(ConfigAdapter::new()));
    let root_snapshot = adapter.import_repo(repo.to_str().unwrap()).unwrap();
    let mut store = SqliteStore::open_in_memory(8).unwrap();
    store.ensure_root(root_snapshot.clone(), "main").unwrap();

    // Commit 1: edit `leaf::val` in SACE to return 42 while keeping disk at 1, and add a helper
    // function `leaf::secret_bonus()` that NEVER exists on disk.
    let mut engine = CommitEngine::new(1);
    let tx1 = engine.begin_tx(&mut store, "agent", "main").unwrap();
    let leaf_ctr = root_snapshot
        .containers
        .values()
        .find(|c| c.path_meta == "src/leaf.rs")
        .unwrap()
        .container_id
        .clone();
    let bonus_body = "pub fn secret_bonus() -> u32 {\n    42\n}";
    let parsed = adapter
        .parse_symbol_in_language("rust", bonus_body)
        .unwrap();
    let mut bonus_sv = sace_model::SymbolVersion {
        symbol_id: "sym_src_leaf__secret_bonus".into(),
        alive: true,
        language: "rust".into(),
        kind: parsed.kind.unwrap(),
        display_name: parsed.display_name.unwrap(),
        namespace: parsed.namespace.unwrap(),
        container_id: leaf_ctr,
        parent_id: None,
        visibility: parsed.visibility.unwrap(),
        body: bonus_body.into(),
        doc: parsed.doc.unwrap_or_default(),
        contract: parsed.contract.unwrap(),
        refs: BTreeSet::new(),
        order_rank: 100,
        body_hash: String::new(),
        version_hash: String::new(),
        body_commit: String::new(),
        meta_commit: String::new(),
        last_commit: String::new(),
        sym_ver: 0,
        source_line: None,
    };
    bonus_sv.rehash();
    engine
        .stage_create_symbol(&store, &adapter, tx1, bonus_sv, None)
        .unwrap();
    let c1 = engine.commit(&mut store, &adapter, tx1).unwrap();
    let mut prev_cid = c1.commit_id.clone();

    // Advance history by 260 commits (> old MAX_DRIFT_HOPS = 256) on `main`, exceeding SQLite's
    // 256-step delta walk so `disk_drift_seeds` must fall back to full snapshot rather than
    // silently dropping `src/leaf.rs` drift.
    let base_snap = store.get_snapshot(&c1.snapshot_id).unwrap();
    let mut latest_snap_id = c1.snapshot_id;
    for step in 2..=262u64 {
        let mut next = base_snap.clone();
        next.snapshot_id = format!("hop_snap_{step}");
        latest_snap_id = store.put_snapshot(next).unwrap();
        let commit = Commit::new(
            vec![prev_cid.clone()],
            latest_snap_id.clone(),
            "agent",
            step,
            BTreeSet::new(),
        );
        let next_cid = store.put_commit(commit).unwrap();
        store
            .cas_ref("main", Some(&prev_cid), next_cid.clone())
            .unwrap();
        prev_cid = next_cid;
    }

    // Corrupt on-disk `src/leaf.rs` as well to prove validation never falls back to disk.
    fs::write(repo.join("src/leaf.rs"), "BROKEN ON DISK {{{{").unwrap();

    // Now edit `root_fn` in `src/lib.rs` to call the SACE-only `leaf::secret_bonus()`.
    let head_snap = store.get_snapshot(&latest_snap_id).unwrap();
    let root_fn = find_symbol(&head_snap, "rust", "root_fn");
    let tx2 = engine.begin_tx(&mut store, "agent", "main").unwrap();
    let mut edited = head_snap.symbols[&root_fn].clone();
    edited.body = "pub fn root_fn() -> u32 {\n    leaf::val() + leaf::secret_bonus()\n}".into();
    edited.rehash();
    engine
        .stage_write(&store, &adapter, tx2, edited, BTreeSet::new())
        .unwrap();
    let landed = engine.commit(&mut store, &adapter, tx2);
    assert!(
        landed.is_ok(),
        "commit past 256 history hops must see SACE-only leaf::secret_bonus(): {landed:?}"
    );
}

/// Red-team regression test (#137): a multi-target Cargo package declaring `[lib]` alongside
/// explicit `[[bin]]` targets (`src/main.rs`, `src/bin/tool.rs`) must validate cleanly on a
/// delta `SqliteStore` in BOTH directions — editing `[lib]` AND editing a `[[bin]]` that never
/// calls `[lib]` — even when every tracked source/manifest on disk is corrupted or deleted and
/// an untracked broken binary sits in `src/bin/`.
#[test]
fn rust_multitarget_package_divergent_disk_lib_and_bin_parity() {
    let ws = TempWorkspace::new("rs_multitarget");
    let repo = ws.path().join("repo");
    let scratch = ws.path().join("scratch");
    let target_dir = ws.path().join("target");
    write_tree(
        &repo,
        &[
            (
                "Cargo.toml",
                "[package]\nname = \"multi_target_demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
                 [lib]\npath = \"src/lib.rs\"\n\
                 [[bin]]\nname = \"app\"\npath = \"src/main.rs\"\n\
                 [[bin]]\nname = \"tool\"\npath = \"src/bin/tool.rs\"\n",
            ),
            (
                "src/lib.rs",
                "pub fn lib_helper(x: i32) -> i32 {\n    x + 1\n}\n",
            ),
            (
                "src/main.rs",
                "fn bin_helper(x: i32) -> i32 {\n    x * 2\n}\n\nfn main() {\n    let _ = bin_helper(3);\n}\n",
            ),
            ("src/bin/tool.rs", "fn main() {\n    let _ = 7i32;\n}\n"),
        ],
    );

    let adapter = RouterAdapter::new()
        .with(
            "rust",
            Box::new(RustAdapter::new(
                Some(&repo),
                Some(scratch),
                Some(target_dir),
            )),
        )
        .with("config", Box::new(ConfigAdapter::new()));
    let root_snapshot = adapter.import_repo(repo.to_str().unwrap()).unwrap();

    let lib_scenario = DivergentDiskScenario {
        language: "rust",
        target_symbol_name: "lib_helper",
        valid_body: "pub fn lib_helper(x: i32) -> i32 {\n    x + 10\n}",
        invalid_body: "pub fn lib_helper(x: i32) -> i32 {\n    \"not-an-int\"\n}",
        comment_only_body: "pub fn lib_helper(x: i32) -> i32 {\n    // comment-only edit\n    x + 1\n}",
        expected_error_marker: "mismatched types",
    };
    let bin_scenario = DivergentDiskScenario {
        language: "rust",
        target_symbol_name: "bin_helper",
        valid_body: "fn bin_helper(x: i32) -> i32 {\n    x * 4\n}",
        invalid_body: "fn bin_helper(x: i32) -> i32 {\n    \"bad-bin-type\"\n}",
        comment_only_body: "fn bin_helper(x: i32) -> i32 {\n    // comment-only bin edit\n    x * 2\n}",
        expected_error_marker: "mismatched types",
    };

    let lib_sym = find_symbol(&root_snapshot, "rust", lib_scenario.target_symbol_name);
    let bin_sym = find_symbol(&root_snapshot, "rust", bin_scenario.target_symbol_name);

    // 1. Matching-disk baselines for both `[lib]` and `[[bin]]` targets.
    assert_eq!(
        run_single_edit(&root_snapshot, &adapter, &lib_sym, lib_scenario.valid_body),
        Verdict::Committed,
        "matching-disk baseline: editing [lib] must commit"
    );
    assert_eq!(
        run_single_edit(&root_snapshot, &adapter, &bin_sym, bin_scenario.valid_body),
        Verdict::Committed,
        "matching-disk baseline: editing [[bin]] without calling [lib] must commit"
    );

    // 2. Diverge disk aggressively: corrupt tracked sources + manifest + drop untracked broken bin.
    let diverge = |disk: &Path| {
        fs::write(disk.join("src/lib.rs"), "CORRUPTED LIB ON DISK {{{").unwrap();
        fs::write(disk.join("src/main.rs"), "CORRUPTED MAIN ON DISK {{{").unwrap();
        fs::write(disk.join("src/bin/tool.rs"), "CORRUPTED TOOL ON DISK {{{").unwrap();
        fs::write(disk.join("Cargo.toml"), "[package\nbroken toml").unwrap();
        fs::write(
            disk.join("src/bin/untracked_broken.rs"),
            "fn main() { {{{ broken untracked bin }\n",
        )
        .unwrap();
    };

    // Record matching-disk invalid-edit baselines before diverging disk.
    let lib_base_inv = run_single_edit(
        &root_snapshot,
        &adapter,
        &lib_sym,
        lib_scenario.invalid_body,
    );
    let bin_base_inv = run_single_edit(
        &root_snapshot,
        &adapter,
        &bin_sym,
        bin_scenario.invalid_body,
    );
    assert!(
        matches!(&lib_base_inv, Verdict::ValidationFailed { messages, .. }
            if messages.iter().any(|m| m.contains(lib_scenario.expected_error_marker))),
        "baseline invalid [lib] edit must fail with type mismatch, got: {lib_base_inv:?}"
    );
    assert!(
        matches!(&bin_base_inv, Verdict::ValidationFailed { messages, .. }
            if messages.iter().any(|m| m.contains(bin_scenario.expected_error_marker))),
        "baseline invalid [[bin]] edit must fail with type mismatch, got: {bin_base_inv:?}"
    );

    diverge(&repo);

    // Diverged disk: valid, comment-only, and invalid edits on `[lib]`.
    assert_eq!(
        run_single_edit(&root_snapshot, &adapter, &lib_sym, lib_scenario.valid_body),
        Verdict::Committed,
        "diverged disk: valid [lib] edit must commit"
    );
    assert_eq!(
        run_single_edit(
            &root_snapshot,
            &adapter,
            &lib_sym,
            lib_scenario.comment_only_body
        ),
        Verdict::Committed,
        "diverged disk: comment-only [lib] edit must commit with zero diagnostics"
    );
    assert_eq!(
        run_single_edit(
            &root_snapshot,
            &adapter,
            &lib_sym,
            lib_scenario.invalid_body
        ),
        lib_base_inv,
        "diverged disk: invalid [lib] edit must match baseline verdict"
    );

    // Diverged disk: valid, comment-only, and invalid edits on `[[bin]]` (independent of `[lib]`).
    assert_eq!(
        run_single_edit(&root_snapshot, &adapter, &bin_sym, bin_scenario.valid_body),
        Verdict::Committed,
        "diverged disk: valid [[bin]] edit must commit"
    );
    assert_eq!(
        run_single_edit(
            &root_snapshot,
            &adapter,
            &bin_sym,
            bin_scenario.comment_only_body
        ),
        Verdict::Committed,
        "diverged disk: comment-only [[bin]] edit must commit with zero diagnostics"
    );
    assert_eq!(
        run_single_edit(
            &root_snapshot,
            &adapter,
            &bin_sym,
            bin_scenario.invalid_body
        ),
        bin_base_inv,
        "diverged disk: invalid [[bin]] edit must match baseline verdict"
    );

    // 3. Delete `Cargo.toml` and `src/main.rs` on disk completely: both targets still validate from snapshot.
    fs::remove_file(repo.join("Cargo.toml")).unwrap();
    fs::remove_file(repo.join("src/main.rs")).unwrap();
    assert_eq!(
        run_single_edit(&root_snapshot, &adapter, &lib_sym, lib_scenario.valid_body),
        Verdict::Committed,
        "missing Cargo.toml + src/main.rs on disk: [lib] edit must still commit"
    );
    assert_eq!(
        run_single_edit(&root_snapshot, &adapter, &bin_sym, bin_scenario.valid_body),
        Verdict::Committed,
        "missing Cargo.toml + src/main.rs on disk: [[bin]] edit must still commit"
    );
}
