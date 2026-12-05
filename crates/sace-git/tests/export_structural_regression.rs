//! Structural surgical-export regressions (#200, #262, #263 and the follow-up corruptions seen
//! on real Rust / Python exports), driven by the REAL adapters: the in-process Python adapter and
//! the `adapters/rs` stdio sidecar.
//!
//! Before the structural splice, `export_surgical` re-derived the exported file from flat member
//! bodies plus a line / statement diff of the projection's "header lines" (every non-symbol map
//! chunk flattened into one list, losing where each chunk sat), re-located by string search in the
//! human file. That:
//! - split multi-line `pub use m::{ … };` statements and dropped re-exports that sit AFTER the
//!   `mod` items of a crate root (they were searched for only before the first member);
//! - appended a new `use` / `import` after the last header statement instead of where the target
//!   projection puts it (reordering imports);
//! - spliced a new / edited child (an `impl` method, a Python method) next to its parent instead of
//!   inside it.
//!
//! Every case asserts the exported bytes are EXACTLY the target file (each edit is a real
//! `git`-style edit of the base file, so the target file is the only correct export) and that
//! re-importing the exported file reproduces the target snapshot (same version hashes).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "test-crate helpers (not only #[test] fns) abort on setup failure by design"
)]

use sace_adapter_py::PyAdapter;
use sace_adapter_stdio::StdioAdapter;
use sace_engine::{LanguageAdapter, SoundnessMode};
use sace_git::{SurgicalExportReport, export_surgical};
use sace_model::Snapshot;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};

static SEQ: AtomicU64 = AtomicU64::new(0);

fn scratch(tag: &str) -> PathBuf {
    let pid = std::process::id();
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("sace-git-structural-{tag}-{pid}-{n}"));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap_or_else(|e| panic!("create {}: {e}", dir.display()));
    dir
}

fn write(root: &Path, rel: &str, text: &str) {
    let path = root.join(rel);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, text).unwrap_or_else(|e| panic!("write {}: {e}", path.display()));
}

/// `(symbol_id, version_hash)` of every live symbol plus each container's header.
fn fingerprint(snapshot: &Snapshot) -> BTreeMap<String, String> {
    let mut out: BTreeMap<String, String> = snapshot
        .symbols
        .values()
        .filter(|sv| sv.alive)
        .map(|sv| (sv.symbol_id.clone(), sv.version_hash.clone()))
        .collect();
    for ctr in snapshot.containers.values() {
        out.insert(
            format!("{}#imports", ctr.container_id),
            ctr.external_imports.join("\u{0}"),
        );
    }
    out
}

/// One adapter under test: how to import a set of files from a fresh directory.
trait Importer {
    fn adapter(&self) -> &dyn LanguageAdapter;
    /// Import `files` (`(rel, text)`) laid out in a fresh directory.
    fn import(&self, files: &[(&str, &str)]) -> Snapshot;
}

/// Export `target` over a checkout holding `base_files`, returning the report and the exported
/// text of `rel`; asserts the export is exactly `target_text` and re-imports to `target`.
fn assert_exports_exactly(
    importer: &dyn Importer,
    base_files: &[(&str, &str)],
    rel: &str,
    target_text: &str,
) -> SurgicalExportReport {
    let base = importer.import(base_files);
    let target_files: Vec<(&str, &str)> = base_files
        .iter()
        .map(|&(path, text)| (path, if path == rel { target_text } else { text }))
        .collect();
    let target = importer.import(&target_files);
    let checkout = scratch("checkout");
    for (path, text) in base_files {
        write(&checkout, path, text);
    }
    let report = export_surgical(importer.adapter(), &base, &target, &checkout, &checkout)
        .unwrap_or_else(|e| panic!("surgical export of {rel}: {e}"));
    let exported = fs::read_to_string(checkout.join(rel)).unwrap();
    let _ = fs::remove_dir_all(&checkout);
    assert_eq!(
        exported, target_text,
        "exported {rel} differs from the target file\n--- exported ---\n{exported}\n--- report ---\n{report:?}"
    );
    assert!(report.files_written.iter().any(|p| p == rel), "{report:?}");
    let exported_files: Vec<(&str, &str)> = base_files
        .iter()
        .map(|&(path, text)| (path, if path == rel { exported.as_str() } else { text }))
        .collect();
    assert_eq!(
        fingerprint(&importer.import(&exported_files)),
        fingerprint(&target),
        "re-importing the exported {rel} must reproduce the target snapshot"
    );
    report
}

// ─────────────────────────────────────────────────────────────────────────────────────────
// Python (real in-process adapter)
// ─────────────────────────────────────────────────────────────────────────────────────────

struct Py(PyAdapter);

impl Importer for Py {
    fn adapter(&self) -> &dyn LanguageAdapter {
        &self.0
    }

    fn import(&self, files: &[(&str, &str)]) -> Snapshot {
        let root = scratch("py-import");
        for (rel, text) in files {
            write(&root, rel, text);
        }
        let rels: Vec<String> = files.iter().map(|(rel, _)| (*rel).to_string()).collect();
        let snapshot = self
            .0
            .import_files(root.to_str().unwrap(), &rels)
            .unwrap_or_else(|e| panic!("import {rels:?}: {e}"));
        let _ = fs::remove_dir_all(&root);
        snapshot
    }
}

fn py() -> Py {
    Py(PyAdapter::new())
}

/// Byte-compile `text` with `python3` when one is available.
fn assert_python_compiles(text: &str) {
    let Some(mut python) = sace_host::python_command(None) else {
        return;
    };
    let dir = scratch("py-compile");
    write(&dir, "check.py", text);
    let Ok(out) = python
        .arg("-c")
        .arg("import sys; compile(open(sys.argv[1], 'rb').read(), sys.argv[1], 'exec')")
        .arg(dir.join("check.py"))
        .output()
    else {
        let _ = fs::remove_dir_all(&dir);
        return;
    };
    let _ = fs::remove_dir_all(&dir);
    assert!(
        out.status.success(),
        "not valid Python:\n{text}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn export_py(rel: &str, base: &str, target: &str) {
    assert_python_compiles(target);
    assert_exports_exactly(&py(), &[(rel, base)], rel, target);
}

/// `db_pillars.py`-shaped module: a docstring, a multi-line `from … import ( … )`, plain imports,
/// a `@dataclass` with fields only, a class with methods and module functions.
const DB_PILLARS: &str = r#""""Database pillar benchmarks."""

from __future__ import annotations

import json
from dataclasses import dataclass, field
from .runners import (
    run_git_worktrees,
    run_sace,
)
import os


@dataclass(frozen=True)
class PillarSpec:
    key: str
    title: str
    weight: float = 1.0


class Runner:
    """Runs one pillar."""

    retries = 3

    def __init__(self, spec: PillarSpec) -> None:
        self.spec = spec

    # Timing helpers.
    def run(self) -> int:
        return len((run_git_worktrees, run_sace, os.sep, json.dumps))

    def label(self) -> str:
        return self.spec.title


def main() -> int:
    return Runner(PillarSpec("merge", "Merge")).run()
"#;

#[test]
fn python_function_edit_keeps_multiline_imports_whole_and_in_order() {
    let target = DB_PILLARS.replace(
        "    return Runner(PillarSpec(\"merge\", \"Merge\")).run()\n",
        "    runner = Runner(PillarSpec(\"merge\", \"Merge\"))\n    return runner.run() + 1\n",
    );
    export_py("bench/db_pillars.py", DB_PILLARS, &target);
}

#[test]
fn python_new_import_in_the_middle_lands_where_the_target_has_it() {
    let target = DB_PILLARS.replace(
        "import json\nfrom dataclasses",
        "import json\nimport time\nfrom dataclasses",
    );
    export_py("bench/db_pillars.py", DB_PILLARS, &target);
}

#[test]
fn python_methodless_dataclass_gains_a_method_inside_the_class() {
    let target = DB_PILLARS.replace(
        "    weight: float = 1.0\n",
        "    weight: float = 1.0\n\n    def slug(self) -> str:\n        return self.key.lower()\n",
    );
    export_py("bench/db_pillars.py", DB_PILLARS, &target);
}

#[test]
fn python_method_added_between_methods_and_method_edited_stay_in_the_class() {
    let target = DB_PILLARS
        .replace(
            "        return len((run_git_worktrees, run_sace, os.sep, json.dumps))\n",
            "        return len((run_git_worktrees, run_sace, os.sep, json.dumps)) + self.retries\n\n    def reset(self) -> None:\n        self.retries = 0\n",
        )
        .replace("        self.spec = spec\n", "        self.spec = spec\n        self.calls = 0\n");
    export_py("bench/db_pillars.py", DB_PILLARS, &target);
}

#[test]
fn python_method_deleted_and_field_added_keep_the_class_whole() {
    let target = DB_PILLARS
        .replace(
            "\n    def label(self) -> str:\n        return self.spec.title\n",
            "",
        )
        .replace(
            "    retries = 3\n",
            "    retries = 3\n    verbose = False\n",
        );
    export_py("bench/db_pillars.py", DB_PILLARS, &target);
}

#[test]
fn python_name_added_to_multiline_import_and_new_import_after_it() {
    let target = DB_PILLARS
        .replace(
            "    run_git_worktrees,\n    run_sace,\n)\nimport os\n",
            "    run_git_worktrees,\n    run_hybrid,\n    run_sace,\n)\nimport os\nimport sys\n",
        )
        .replace(
            "os.sep, json.dumps",
            "os.sep, json.dumps, run_hybrid, sys.argv",
        );
    export_py("bench/db_pillars.py", DB_PILLARS, &target);
}

#[test]
fn python_new_top_level_statements_between_functions_keep_their_blank_lines() {
    // `db_pillars.py` at d5674a1: a module constant and a function added between existing
    // top-level declarations. Python bodies own their trailing blank lines, so the flat splice's
    // extra `\n\n` separator doubled them.
    let target = DB_PILLARS.replace(
        "\n\ndef main() -> int:\n",
        "\n\n# Outline kinds that are layout.\nLAYOUT_KINDS = frozenset({\"import\", \"trivia\"})\n\n\ndef helper() -> int:\n    return 2\n\n\ndef main() -> int:\n",
    );
    export_py("bench/db_pillars.py", DB_PILLARS, &target);
}

// ─────────────────────────────────────────────────────────────────────────────────────────
// Python edits made IN SACE (issue #283): delete / add symbols, add imports, new modules
// ─────────────────────────────────────────────────────────────────────────────────────────

/// Run `git args...` in `dir` (the caller checks the status).
fn git(dir: &Path, args: &[&str]) -> std::process::Output {
    sace_host::command("git")
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "user.name=sace",
            "-c",
            "user.email=sace@example.invalid",
        ])
        .args(args)
        .output()
        .unwrap_or_else(|e| panic!("git {args:?}: {e}"))
}

/// A Git checkout holding `files`, committed.
fn git_checkout(files: &[(&str, &str)]) -> PathBuf {
    let dir = scratch("py-git");
    for (rel, text) in files {
        write(&dir, rel, text);
    }
    for args in [
        &["init", "-q"][..],
        &["add", "-A"][..],
        &["commit", "-q", "-m", "base"][..],
    ] {
        let out = git(&dir, args);
        assert!(out.status.success(), "git {args:?}: {out:?}");
    }
    dir
}

/// `git diff --check` over the work tree (new files included via intent-to-add) must be clean.
fn assert_git_diff_check_clean(checkout: &Path) {
    let add = git(checkout, &["add", "-N", "."]);
    assert!(add.status.success(), "{add:?}");
    let out = git(checkout, &["diff", "--check"]);
    assert!(
        out.status.success(),
        "git diff --check failed:\n{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Surgically export `target` (an in-SACE edit of `base`, imported from `files`) into a Git
/// checkout of `files`; returns the checkout (caller removes it) after `git diff --check` passed.
fn export_sace_edit(files: &[(&str, &str)], base: &Snapshot, target: &Snapshot) -> PathBuf {
    let checkout = git_checkout(files);
    export_surgical(&PyAdapter::new(), base, target, &checkout, &checkout)
        .unwrap_or_else(|e| panic!("surgical export: {e}"));
    assert_git_diff_check_clean(&checkout);
    checkout
}

fn container_mut<'a>(snapshot: &'a mut Snapshot, rel: &str) -> &'a mut sace_model::Container {
    snapshot
        .containers
        .values_mut()
        .find(|c| c.path_meta == rel)
        .unwrap_or_else(|| panic!("no container {rel}"))
}

fn symbol_id(snapshot: &Snapshot, name: &str) -> String {
    snapshot
        .symbols
        .values()
        .find(|s| s.alive && s.display_name == name)
        .unwrap_or_else(|| panic!("no symbol {name}"))
        .symbol_id
        .clone()
}

/// Python's own view of `text`'s module docstring (`None` when `python3` is unavailable).
fn python_docstring(text: &str) -> Option<String> {
    let mut python = sace_host::python_command(None)?;
    let dir = scratch("py-doc");
    write(&dir, "m.py", text);
    let out = python
        .args(["-X", "utf8", "-c"])
        .arg("import ast, sys; print(repr(ast.get_docstring(ast.parse(open(sys.argv[1], 'rb').read()))))")
        .arg(dir.join("m.py"))
        .output()
        .ok();
    let _ = fs::remove_dir_all(&dir);
    out.filter(|out| out.status.success())
        .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

#[test]
fn python_deleting_the_last_symbol_in_sace_leaves_no_blank_lines_at_eof() {
    let rel = "scripts/query_split/churn_replay.py";
    let text = "import os\n\n\ndef replay():\n    return os.sep\n\n\ndef last():\n    return 2\n";
    let base = py().import(&[(rel, text)]);
    let mut target = base.clone();
    let last = symbol_id(&target, "last");
    target.symbols.get_mut(&last).unwrap().alive = false;
    let ctr = container_mut(&mut target, rel);
    ctr.members.retain(|m| *m != last);
    ctr.rehash();
    target.compute_id();
    let checkout = export_sace_edit(&[(rel, text)], &base, &target);
    let exported = fs::read_to_string(checkout.join(rel)).unwrap();
    let _ = fs::remove_dir_all(&checkout);
    assert_eq!(
        exported,
        "import os\n\n\ndef replay():\n    return os.sep\n"
    );
}

#[test]
fn python_import_added_in_sace_keeps_the_docstring_first_and_noqa_intact() {
    let rel = "scripts/query_split/module_graph.py";
    let text = concat!(
        "\"\"\"Module graph of the query split.\"\"\"\n",
        "from __future__ import annotations\n",
        "\n",
        "import sys\n",
        "\n",
        "sys.path.insert(0, \"scripts\")\n",
        "from query_split import graph  # noqa: E402\n",
        "\n",
        "\n",
        "def run():\n",
        "    return graph\n",
    );
    let base = py().import(&[(rel, text)]);
    let mut target = base.clone();
    let ctr = container_mut(&mut target, rel);
    for line in ["import json", "import os", "import re"] {
        ctr.external_imports.push(line.into());
    }
    ctr.rehash();
    target.compute_id();
    let checkout = export_sace_edit(&[(rel, text)], &base, &target);
    let exported = fs::read_to_string(checkout.join(rel)).unwrap();
    let _ = fs::remove_dir_all(&checkout);
    assert_eq!(
        exported,
        text.replace(
            "import sys\n",
            "import sys\nimport json\nimport os\nimport re\n"
        )
    );
    assert!(exported.starts_with("\"\"\"Module graph"), "{exported}");
    assert!(
        exported.contains("from query_split import graph  # noqa: E402\n"),
        "{exported}"
    );
    assert_python_compiles(&exported);
    if let Some(doc) = python_docstring(&exported) {
        assert_eq!(
            doc, "'Module graph of the query split.'",
            "__doc__ lost:\n{exported}"
        );
    }
}

#[test]
fn python_stdlib_import_added_in_sace_lands_before_local_imports() {
    let rel = "scripts/query_split/test_query_split.py";
    let text = "import os\n\nfrom query_split import graph\nfrom .helpers import fixture\n\n\ndef test_split():\n    assert graph(fixture(os.sep))\n";
    let files = [
        (rel, text),
        (
            "scripts/query_split/graph.py",
            "def graph(x):\n    return x\n",
        ),
    ];
    let base = py().import(&files);
    let mut target = base.clone();
    let ctr = container_mut(&mut target, rel);
    ctr.external_imports.push("from pathlib import Path".into());
    ctr.rehash();
    target.compute_id();
    let checkout = export_sace_edit(&files, &base, &target);
    let exported = fs::read_to_string(checkout.join(rel)).unwrap();
    let _ = fs::remove_dir_all(&checkout);
    assert_eq!(
        exported,
        text.replace("import os\n", "import os\nfrom pathlib import Path\n")
    );
    assert_python_compiles(&exported);
}

#[test]
fn python_module_created_in_sace_is_projected_pep8_style() {
    let seed_rel = "scripts/query_split/execution_seed.py";
    let rel = "scripts/query_split/execution_modules.py";
    let seed = "SEED = 0\n";
    let base = py().import(&[(seed_rel, seed)]);
    let mut target = base.clone();
    let template = target.symbols.values().next().unwrap().clone();
    let mut ctr = target.containers.values().next().unwrap().clone();
    ctr.container_id = "ctr_execution_modules".into();
    ctr.path_meta = rel.into();
    ctr.members.clear();
    ctr.external_imports = vec![
        "import os".into(),
        "from .graph import build".into(),
        "import sys".into(),
    ];
    for (rank, (name, kind, body)) in [
        ("__doc", "statement", "\"\"\"Execution modules.\"\"\"\n"),
        ("LIMIT", "variable", "LIMIT = 10\n\n\n"),
        ("NAMES", "variable", "NAMES = (\"a\", \"b\")\n"),
        (
            "collect",
            "function",
            "def collect():\n    return build(os.sep, sys.argv, LIMIT)\n\n\n",
        ),
        ("Module", "class", "class Module:\n    names = NAMES\n"),
        ("DEFAULT", "variable", "DEFAULT = Module()"),
    ]
    .into_iter()
    .enumerate()
    {
        let mut sv = template.renamed(name);
        sv.symbol_id = format!("sym_execution_modules__{name}");
        sv.kind = kind.into();
        sv.body = body.into();
        sv.container_id = ctr.container_id.clone();
        sv.order_rank = u64::try_from(rank).unwrap() + 1;
        sv.source_line = None;
        sv.rehash();
        ctr.members.push(sv.symbol_id.clone());
        target.symbols.insert(sv.symbol_id.clone(), sv);
    }
    ctr.rehash();
    target.containers.insert(ctr.container_id.clone(), ctr);
    target.compute_id();
    let checkout = export_sace_edit(&[(seed_rel, seed)], &base, &target);
    let exported = fs::read_to_string(checkout.join(rel)).unwrap();
    let _ = fs::remove_dir_all(&checkout);
    assert_eq!(
        exported,
        concat!(
            "\"\"\"Execution modules.\"\"\"\n",
            "import os\n",
            "import sys\n",
            "from .graph import build\n",
            "\n",
            "LIMIT = 10\n",
            "NAMES = (\"a\", \"b\")\n",
            "\n",
            "\n",
            "def collect():\n",
            "    return build(os.sep, sys.argv, LIMIT)\n",
            "\n",
            "\n",
            "class Module:\n",
            "    names = NAMES\n",
            "\n",
            "\n",
            "DEFAULT = Module()\n",
        )
    );
    assert_python_compiles(&exported);
    if let Some(doc) = python_docstring(&exported) {
        assert_eq!(doc, "'Execution modules.'", "__doc__ lost:\n{exported}");
    }
}

// ─────────────────────────────────────────────────────────────────────────────────────────
// Rust (real `adapters/rs` stdio sidecar)
// ─────────────────────────────────────────────────────────────────────────────────────────

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .unwrap()
        .to_path_buf()
}

/// Build `adapters/rs` (its own Cargo workspace and `target/`) once per test binary, like
/// `sace-sim`'s Rust E2E suite. `SACE_RS_ADAPTER_BIN` runs against a prebuilt binary instead
/// (e.g. an older build, to confirm these tests fail without the fix).
fn rs_adapter_bin() -> PathBuf {
    static BIN: OnceLock<PathBuf> = OnceLock::new();
    BIN.get_or_init(|| {
        if let Some(bin) = std::env::var_os("SACE_RS_ADAPTER_BIN") {
            return PathBuf::from(bin);
        }
        let root = workspace_root();
        let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_string());
        let status = sace_host::command(cargo)
            .args(["build", "--quiet", "--manifest-path"])
            .arg(root.join("adapters/rs/Cargo.toml"))
            .env_remove("CARGO_TARGET_DIR")
            .env_remove("CARGO_BUILD_TARGET_DIR")
            .current_dir(root.join("adapters/rs"))
            .status()
            .expect("run cargo build for adapters/rs");
        assert!(status.success(), "cargo build of adapters/rs failed");
        root.join("adapters/rs/target/debug")
            .join(format!("sace-adapter-rs{}", std::env::consts::EXE_SUFFIX))
    })
    .clone()
}

struct Rs {
    adapter: StdioAdapter,
    scratch: PathBuf,
}

impl Drop for Rs {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.scratch);
    }
}

fn rs() -> Rs {
    let scratch = scratch("rs-scratch");
    let target = workspace_root().join("target").join("sace-rs-check");
    let adapter = StdioAdapter::spawn_with_env(
        "rust",
        SoundnessMode::StaticSound,
        rs_adapter_bin().to_str().unwrap(),
        &[],
        &[
            ("SACE_RS_SCRATCH_DIR", scratch.to_str().unwrap()),
            ("SACE_RS_TARGET_DIR", target.to_str().unwrap()),
        ],
    )
    .expect("spawn the adapters/rs sidecar");
    Rs { adapter, scratch }
}

impl Importer for Rs {
    fn adapter(&self) -> &dyn LanguageAdapter {
        &self.adapter
    }

    fn import(&self, files: &[(&str, &str)]) -> Snapshot {
        let root = scratch("rs-import");
        write(
            &root,
            "Cargo.toml",
            "[package]\nname = \"store\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        );
        for (rel, text) in files {
            write(&root, rel, text);
        }
        let rels: Vec<String> = files.iter().map(|(rel, _)| (*rel).to_string()).collect();
        let snapshot = self
            .adapter
            .import_files(root.to_str().unwrap(), &rels)
            .unwrap_or_else(|e| panic!("import {rels:?}: {e}"));
        let _ = fs::remove_dir_all(&root);
        snapshot
    }
}

/// A crate root shaped like `sace-engine/src/lib.rs`: `mod`s, then multi-line `pub use`
/// re-exports AFTER the items, `use` lines, a struct with an `impl` block and functions.
const LIB_RS: &str = "//! Store crate.

mod commit;
mod merge;

pub use commit::{
    CommitEngine, CommitError,
    CommitOptions,
};
pub use merge::{MergeOutcome, merge_two};
";

const COMMIT_RS: &str = "pub struct CommitEngine;
pub struct CommitError;
pub struct CommitOptions;
pub struct CommitReport;
";

const MERGE_RS: &str = "//! Merging.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

pub struct MergeOutcome {
    items: BTreeMap<u32, String>,
}

impl MergeOutcome {
    pub fn new() -> Self {
        Self {
            items: BTreeMap::new(),
        }
    }

    /// Number of merged items.
    pub fn len(&self) -> usize {
        self.items.len()
    }
}

impl fmt::Display for MergeOutcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, \"{}\", self.len())
    }
}

pub fn merge_two(a: &BTreeSet<u32>, b: &BTreeSet<u32>) -> usize {
    a.union(b).count()
}
";

fn rust_files<'a>(lib: &'a str, merge: &'a str) -> [(&'static str, &'a str); 3] {
    [
        ("src/lib.rs", lib),
        ("src/commit.rs", COMMIT_RS),
        ("src/merge.rs", merge),
    ]
}

#[test]
fn rust_item_added_to_multiline_pub_use_after_mod_items() {
    let target = LIB_RS.replace(
        "    CommitOptions,\n};",
        "    CommitOptions, CommitReport,\n};",
    );
    assert_exports_exactly(&rs(), &rust_files(LIB_RS, MERGE_RS), "src/lib.rs", &target);
}

#[test]
fn rust_item_removed_from_multiline_pub_use_after_mod_items() {
    let target = LIB_RS.replace("    CommitEngine, CommitError,\n", "    CommitEngine,\n");
    assert_exports_exactly(&rs(), &rust_files(LIB_RS, MERGE_RS), "src/lib.rs", &target);
}

#[test]
fn rust_method_added_to_impl_stays_inside_the_impl() {
    let target = MERGE_RS.replace(
        "        self.items.len()\n    }\n}\n\nimpl fmt::Display",
        "        self.items.len()\n    }\n\n    pub fn is_empty(&self) -> bool {\n        self.items.is_empty()\n    }\n}\n\nimpl fmt::Display",
    );
    assert_exports_exactly(
        &rs(),
        &rust_files(LIB_RS, MERGE_RS),
        "src/merge.rs",
        &target,
    );
}

#[test]
fn rust_method_edited_inside_impl_stays_inside_the_impl() {
    let target = MERGE_RS.replace(
        "        self.items.len()\n",
        "        self.items.len() + 1\n",
    );
    assert_exports_exactly(
        &rs(),
        &rust_files(LIB_RS, MERGE_RS),
        "src/merge.rs",
        &target,
    );
}

#[test]
fn rust_function_edit_keeps_imports_in_place() {
    let target = MERGE_RS.replace(
        "    a.union(b).count()\n",
        "    a.intersection(b).count()\n",
    );
    assert_exports_exactly(
        &rs(),
        &rust_files(LIB_RS, MERGE_RS),
        "src/merge.rs",
        &target,
    );
}

#[test]
fn rust_new_use_in_the_middle_lands_where_the_target_has_it() {
    let target = MERGE_RS
        .replace(
            "use std::collections::{BTreeMap, BTreeSet};\nuse std::fmt;\n",
            "use std::collections::{BTreeMap, BTreeSet};\nuse std::cell::Cell;\nuse std::fmt;\n",
        )
        .replace(
            "    a.union(b).count()\n",
            "    a.union(b).count() + Cell::new(0).get()\n",
        );
    assert_exports_exactly(
        &rs(),
        &rust_files(LIB_RS, MERGE_RS),
        "src/merge.rs",
        &target,
    );
}

#[test]
fn rust_method_added_first_and_method_renamed_stay_inside_their_impls() {
    let target = MERGE_RS
        .replace(
            "impl MergeOutcome {\n    pub fn new() -> Self {",
            "impl MergeOutcome {\n    pub const LIMIT: usize = 8;\n\n    pub fn new() -> Self {",
        )
        .replace(
            "    pub fn len(&self) -> usize {",
            "    pub fn count(&self) -> usize {",
        )
        .replace("self.len())", "self.count())");
    assert_exports_exactly(
        &rs(),
        &rust_files(LIB_RS, MERGE_RS),
        "src/merge.rs",
        &target,
    );
}

#[test]
fn rust_new_pub_use_between_re_exports_lands_where_the_target_has_it() {
    // `sace-engine/src/lib.rs` at 17faa1d: `pub use policy::PolicyContext;` added between
    // existing re-exports was appended after the last one instead.
    let target = LIB_RS.replace(
        "};
pub use merge::",
        "};
pub use commit::CommitReport;
pub use merge::",
    );
    assert_exports_exactly(&rs(), &rust_files(LIB_RS, MERGE_RS), "src/lib.rs", &target);
}
