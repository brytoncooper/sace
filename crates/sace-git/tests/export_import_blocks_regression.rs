//! Regression suite for #262 / #263: surgical export (`export_pr`'s splice into the human Git
//! file) must keep multi-line import blocks and class bodies syntactically intact.
//!
//! - #262 (Rust): a modified multi-line `pub use spawn::{ … };` exported its closing `};` BEFORE
//!   the imported names, because the header delta ran line by line: changed item lines were cut
//!   and re-inserted after the last kept header line (`};`).
//! - #262 (Python): a name added to a multi-line `from m import ( … )` landed after the block's
//!   closing `)` (an `IndentationError`) for the same reason.
//! - #263 (Python): a method added to a previously methodless `@dataclass` exported its
//!   `pass  # sace:python-method=…` anchor inside the class and the method body as a top-level
//!   statement after it, because the flat splice inserted the new CHILD next to its parent.
//!
//! Every case asserts the exact spliced bytes (the target file, with every untouched byte of the
//! human base file kept) and that the export stayed surgical (no full-projection fallback).
//! Python output is also byte-compiled when a `python3` is on `PATH`.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "test-crate helpers (not only #[test] fns) abort on setup failure by design"
)]

use sace_adapter_py::PyAdapter;
use sace_engine::{CompatClass, LanguageAdapter, SoundnessMode};
use sace_git::{SurgicalExportReport, export_surgical};
use sace_model::{
    Container, ContainerId, Contract, Diagnostic, ProjectedContainer, Snapshot, SymbolId,
    SymbolMapEntry, SymbolVersion,
};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static SEQ: AtomicU64 = AtomicU64::new(0);

fn scratch(tag: &str) -> PathBuf {
    let pid = std::process::id();
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("sace-git-262-{tag}-{pid}-{n}"));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap_or_else(|e| panic!("create {}: {e}", dir.display()));
    dir
}

fn write(root: &Path, rel: &str, text: &str) {
    let path = root.join(rel);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, text).unwrap_or_else(|e| panic!("write {}: {e}", path.display()));
}

/// Surgically export `target` over a checkout holding the `base_text` of `rel`, returning the
/// report and the exported file.
fn export(
    adapter: &dyn LanguageAdapter,
    base: &Snapshot,
    target: &Snapshot,
    rel: &str,
    base_text: &str,
) -> (SurgicalExportReport, String) {
    let checkout = scratch("checkout");
    write(&checkout, rel, base_text);
    let report = export_surgical(adapter, base, target, &checkout, &checkout)
        .unwrap_or_else(|e| panic!("surgical export of {rel}: {e}"));
    let text = fs::read_to_string(checkout.join(rel)).unwrap();
    let _ = fs::remove_dir_all(&checkout);
    (report, text)
}

fn assert_spliced(report: &SurgicalExportReport, rel: &str) {
    assert_eq!(report.spliced, vec![rel.to_string()], "{report:?}");
    assert!(report.full_projection.is_empty(), "{report:?}");
}

// ─────────────────────────────────────────────────────────────────────────────────────────
// Python (real adapter)
// ─────────────────────────────────────────────────────────────────────────────────────────

fn import_py(rel: &str, text: &str) -> Snapshot {
    let root = scratch("py-import");
    write(&root, rel, text);
    let snapshot = PyAdapter::new()
        .import_files(root.to_str().unwrap(), &[rel.to_string()])
        .unwrap_or_else(|e| panic!("import {rel}: {e}"));
    let _ = fs::remove_dir_all(&root);
    snapshot
}

/// Byte-compile `text` with `python3` when one is available (the exact-bytes assertions already
/// pin the output; this guards the syntax claim independently).
fn assert_python_compiles(rel: &str, text: &str) {
    let Some(mut python) = sace_host::python_command(None) else {
        return;
    };
    let dir = scratch("py-compile");
    write(&dir, rel, text);
    let Ok(out) = python
        .arg("-c")
        .arg("import sys; compile(open(sys.argv[1], 'rb').read(), sys.argv[1], 'exec')")
        .arg(dir.join(rel))
        .output()
    else {
        let _ = fs::remove_dir_all(&dir);
        return;
    };
    let _ = fs::remove_dir_all(&dir);
    assert!(
        out.status.success(),
        "exported {rel} is not valid Python:\n{text}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn export_py(rel: &str, base_text: &str, target_text: &str) -> String {
    let base = import_py(rel, base_text);
    let target = import_py(rel, target_text);
    let (report, text) = export(&PyAdapter::new(), &base, &target, rel, base_text);
    assert_spliced(&report, rel);
    assert_python_compiles(rel, &text);
    text
}

const CLI_BASE: &str = r#""""Benchmark CLI."""

from __future__ import annotations

from .runners import (
    run_git_worktrees,
    run_sace,
)
import os


def main() -> int:
    return len((run_git_worktrees, run_sace, os.sep))
"#;

#[test]
fn python_name_added_to_multiline_from_import_stays_inside_the_block() {
    // #262: before the fix `    run_hybrid,` was cut from the block and re-inserted after the
    // block's closing `)` / `import os` (an `IndentationError`).
    let target = CLI_BASE
        .replace(
            "    run_git_worktrees,\n",
            "    run_git_worktrees,\n    run_hybrid,\n",
        )
        .replace(
            "run_git_worktrees, run_sace,",
            "run_git_worktrees, run_hybrid, run_sace,",
        );
    assert_eq!(export_py("bench/cli.py", CLI_BASE, &target), target);
}

#[test]
fn python_new_import_lands_after_a_rewrapped_multiline_block() {
    // A new import statement plus a re-wrapped `from … import ( … )` block: the block is
    // rewritten in place and the new import goes after the last header STATEMENT, never
    // between the block's lines.
    let target = CLI_BASE
        .replace(
            "from .runners import (\n    run_git_worktrees,\n    run_sace,\n)\nimport os\n",
            "from .runners import (\n    run_git_worktrees,\n    run_hybrid,\n    run_sace,\n)\nimport os\nimport json\n",
        )
        .replace("os.sep))", "os.sep, json.dumps, run_hybrid))");
    assert_eq!(export_py("bench/cli.py", CLI_BASE, &target), target);
}

const PILLARS_BASE: &str = r#""""Pillar specs."""

from dataclasses import dataclass


@dataclass(frozen=True)
class PillarSpec:
    key: str
    title: str


PILLARS = (PillarSpec("merge", "Merge"),)
"#;

#[test]
fn python_method_added_to_methodless_dataclass_stays_in_the_class() {
    // #263: before the fix the export kept `pass  # sace:python-method=…` in the class and
    // spliced the method body as a top-level statement after it.
    let target = PILLARS_BASE.replace(
        "    title: str\n",
        "    title: str\n\n    def label(self) -> str:\n        return f\"{self.key}: {self.title}\"\n",
    );
    let text = export_py("pillars/__init__.py", PILLARS_BASE, &target);
    assert!(!text.contains("sace:python-method"), "{text}");
    assert_eq!(text, target);
}

#[test]
fn python_method_added_after_a_trailing_method_stays_in_the_class() {
    // A class that already ends in a method: the class's projected span must cover that
    // trailing child, so the splice stays surgical and in the class.
    let base = PILLARS_BASE.replace(
        "    title: str\n",
        "    title: str\n\n    def slug(self) -> str:\n        return self.key\n",
    );
    let target = base.replace(
        "        return self.key\n",
        "        return self.key\n\n    def label(self) -> str:\n        return self.title\n",
    );
    assert_eq!(export_py("pillars/__init__.py", &base, &target), target);
}

// ─────────────────────────────────────────────────────────────────────────────────────────
// Rust (hermetic stand-in for the `adapters/rs` sidecar)
// ─────────────────────────────────────────────────────────────────────────────────────────

/// The Rust sidecar's export shape: the container header (`//!` docs and `use` statements, a
/// multi-line `use` kept as written) projects line for line ahead of the items, and every item
/// is one symbol. Uses only `sace-engine` / `sace-model`.
#[derive(Debug)]
struct RustLikeAdapter;

impl RustLikeAdapter {
    const LANGUAGE: &'static str = "rustlike";
    const CONTAINER: &'static str = "ctr_rustlike_lib";

    fn contract() -> Contract {
        Contract::new(Self::LANGUAGE, "item")
    }

    /// One container at `rel`: `header` lines, then the `(id, body)` items.
    fn snapshot(rel: &str, header: &str, items: &[(&str, &str)]) -> Snapshot {
        let mut snap = Snapshot::default();
        let mut ctr = Container::new(Self::CONTAINER, Self::LANGUAGE, Self::LANGUAGE, rel, true);
        ctr.external_imports = vec![header.to_string()];
        for (rank, (id, body)) in (1u64..).zip(items) {
            let mut sv = SymbolVersion {
                symbol_id: (*id).to_string(),
                alive: true,
                language: Self::LANGUAGE.into(),
                kind: "item".into(),
                display_name: (*id).to_string(),
                namespace: "value".into(),
                container_id: Self::CONTAINER.into(),
                parent_id: None,
                visibility: "public".into(),
                doc: String::new(),
                body: (*body).to_string(),
                contract: Self::contract(),
                refs: BTreeSet::new(),
                order_rank: rank * 1024,
                body_hash: String::new(),
                version_hash: String::new(),
                body_commit: String::new(),
                meta_commit: String::new(),
                last_commit: String::new(),
                sym_ver: 0,
                source_line: None,
            };
            sv.rehash();
            ctr.members.push(sv.symbol_id.clone());
            snap.symbols.insert(sv.symbol_id.clone(), sv);
        }
        ctr.rehash();
        snap.containers.insert(ctr.container_id.clone(), ctr);
        snap.compute_id();
        snap
    }
}

impl LanguageAdapter for RustLikeAdapter {
    fn language(&self) -> &str {
        Self::LANGUAGE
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

    /// `header\n\n` + items joined by blank lines + `\n`.
    fn project_container(
        &self,
        snapshot: &Snapshot,
        container_id: &ContainerId,
    ) -> Result<ProjectedContainer, String> {
        let ctr = snapshot
            .containers
            .get(container_id)
            .ok_or_else(|| format!("container `{container_id}` not found"))?;
        let mut text = ctr.external_imports.join("\n");
        let mut map = vec![SymbolMapEntry {
            start_byte: 0,
            end_byte: text.len(),
            symbol_id: None,
            line_offset: 0,
        }];
        for sv in ctr
            .members
            .iter()
            .filter_map(|id| snapshot.symbols.get(id))
            .filter(|sv| sv.alive)
        {
            text.push_str("\n\n");
            let start = text.len();
            text.push_str(&sv.body);
            map.push(SymbolMapEntry {
                start_byte: start,
                end_byte: text.len(),
                symbol_id: Some(sv.symbol_id.clone()),
                line_offset: 1,
            });
        }
        text.push('\n');
        Ok(ProjectedContainer {
            files: BTreeMap::from([(ctr.path_meta.clone(), text)]),
            maps: BTreeMap::from([(ctr.path_meta.clone(), map)]),
        })
    }
}

/// `crates/sace-host/src/lib.rs` before PR #258.
const HOST_HEADER_BASE: &str = "//! Shared host primitives.

pub use program::{ProjectBins, find_program, program_command, resolve_program};
pub use spawn::{
    BoundedExit, kill_group_args, kill_tree, spawn_bounded, spawn_in_group, timeout_from_env,
    timeout_from_value, wait_bounded,
};";

/// The same header after PR #258 added `spawn_in_group_with_stdin` (rustfmt re-wraps the list).
const HOST_HEADER_TARGET: &str = "//! Shared host primitives.

pub use program::{ProjectBins, find_program, program_command, resolve_program};
pub use spawn::{
    BoundedExit, kill_group_args, kill_tree, spawn_bounded, spawn_in_group,
    spawn_in_group_with_stdin, timeout_from_env, timeout_from_value, wait_bounded,
};";

const HOST_ITEMS: [(&str, &str); 2] = [
    ("sym_mods", "mod program;\nmod spawn;"),
    ("sym_host", "pub fn host() -> u32 {\n    1\n}"),
];

fn rust_file(header: &str) -> String {
    let items: Vec<&str> = HOST_ITEMS.iter().map(|(_, body)| *body).collect();
    format!("{header}\n\n{}\n", items.join("\n\n"))
}

#[test]
fn rust_rewrapped_multiline_pub_use_keeps_its_closing_brace_last() {
    let rel = "crates/sace-host/src/lib.rs";
    let base = RustLikeAdapter::snapshot(rel, HOST_HEADER_BASE, &HOST_ITEMS);
    let target = RustLikeAdapter::snapshot(rel, HOST_HEADER_TARGET, &HOST_ITEMS);
    let base_text = rust_file(HOST_HEADER_BASE);
    let (report, text) = export(&RustLikeAdapter, &base, &target, rel, &base_text);
    assert_spliced(&report, rel);
    // Before the fix: `pub use spawn::{\n};\n    BoundedExit, …` (closing brace first).
    assert!(!text.contains("pub use spawn::{\n};"), "{text}");
    assert_eq!(text, rust_file(HOST_HEADER_TARGET));
}

#[test]
fn rust_new_use_lands_after_the_multiline_block_and_edits_stay_in_place() {
    let rel = "src/lib.rs";
    let target_header = HOST_HEADER_TARGET.replace(
        "    spawn_in_group_with_stdin, timeout_from_env, timeout_from_value, wait_bounded,\n};",
        "    spawn_in_group_with_stdin, timeout_from_env, timeout_from_value, wait_bounded,\n};\npub use std::time::Duration;",
    );
    let base = RustLikeAdapter::snapshot(rel, HOST_HEADER_BASE, &HOST_ITEMS);
    let target = RustLikeAdapter::snapshot(rel, &target_header, &HOST_ITEMS);
    let (report, text) = export(
        &RustLikeAdapter,
        &base,
        &target,
        rel,
        &rust_file(HOST_HEADER_BASE),
    );
    assert_spliced(&report, rel);
    assert_eq!(text, rust_file(&target_header));
}
