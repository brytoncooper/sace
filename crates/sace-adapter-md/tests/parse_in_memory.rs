//! `parse_in_memory` returns exactly what `import_files` returns for a scratch root holding only
//! that file (same containers, symbols, refs, contracts and snapshot id), without touching disk:
//! a link to a file outside the snapshot is broken in both.

#![allow(
    clippy::unwrap_used,
    reason = "test-crate helpers (not only #[test] fns) abort on setup failure by design; \
              clippy.toml's allow-*-in-tests only covers #[test]/#[cfg(test)] items"
)]

use sace_adapter_md::{BROKEN_LINK_PREFIX, MarkdownAdapter, MarkdownOverlay};
use sace_engine::{CompatClass, InMemoryParseError, LanguageAdapter, SoundnessMode};
use sace_model::{
    Container, ContainerId, Contract, Diagnostic, ProjectedContainer, Snapshot, SymbolId,
    SymbolVersion,
};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

/// Tests of one binary run in parallel: every scratch root gets its own directory.
static NEXT_SCRATCH: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn import_from_disk(adapter: &dyn LanguageAdapter, path: &str, content: &str) -> Snapshot {
    let dir = Scratch(std::env::temp_dir().join(format!(
        "sace-md-in-memory-{}-{}-{}",
        std::process::id(),
        NEXT_SCRATCH.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        path.replace('/', "_")
    )));
    let _ = std::fs::remove_dir_all(&dir.0);
    let file = dir.0.join(path);
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, content).unwrap();
    adapter
        .import_files(&dir.0.to_string_lossy(), &[path.to_string()])
        .unwrap()
}

const DOC: &str = "# Guide\n\nSee [setup](#setup), [missing](../other/missing.md), \
[code](src/lib.rs) and [root](/).\n\n## Setup\n\nRun `make`.\n";

#[test]
fn markdown_parse_in_memory_matches_a_one_file_import_with_broken_links() {
    let adapter = MarkdownAdapter::new();
    for (path, content) in [
        ("docs/guide.md", DOC),
        (
            "README.md",
            "# Top\n\n[self](README.md) [gone](nope/x.md)\n",
        ),
        ("src/lib.rs", "fn not_markdown() {}\n"),
    ] {
        let in_memory = adapter.parse_in_memory(path, content).unwrap();
        assert_eq!(
            in_memory,
            import_from_disk(&adapter, path, content),
            "{path}"
        );
    }
    let snapshot = adapter.parse_in_memory("docs/guide.md", DOC).unwrap();
    assert!(
        snapshot
            .symbols
            .values()
            .any(|sv| sv.refs.iter().any(|e| e.to.starts_with(BROKEN_LINK_PREFIX))),
        "the off-snapshot links stay broken"
    );
    for sv in snapshot.symbols.values() {
        assert_eq!(adapter.is_public(sv), sv.visibility == "public");
    }
}

/// One container per `.line` file, one symbol per line; reads the file from disk or memory.
struct Lines {
    in_memory: bool,
}

impl Lines {
    fn import(path: &str, content: &str) -> Snapshot {
        let cid = format!("ctr_{path}");
        let mut snapshot = Snapshot::default();
        let mut container = Container::new(cid.clone(), "line", "file", path, true);
        for (i, line) in content.lines().enumerate() {
            let id = format!("{cid}#{i}");
            let mut sv = SymbolVersion {
                symbol_id: id.clone(),
                alive: true,
                language: "line".into(),
                kind: "line".into(),
                display_name: line.into(),
                namespace: String::new(),
                container_id: cid.clone(),
                parent_id: None,
                visibility: "exported".into(),
                body: line.into(),
                doc: String::new(),
                contract: Contract::new("line", line),
                refs: BTreeSet::new(),
                order_rank: u64::try_from(i).unwrap(),
                body_hash: String::new(),
                version_hash: String::new(),
                body_commit: String::new(),
                meta_commit: String::new(),
                last_commit: String::new(),
                sym_ver: 0,
                source_line: None,
            };
            sv.rehash();
            container.members.push(id.clone());
            snapshot.symbols.insert(id, sv);
        }
        container.rehash();
        snapshot.containers.insert(cid, container);
        snapshot.compute_id();
        snapshot
    }
}

impl LanguageAdapter for Lines {
    fn language(&self) -> &'static str {
        "line"
    }
    fn soundness_mode(&self) -> SoundnessMode {
        SoundnessMode::DynamicPartial
    }
    fn compute_derived_writes(
        &self,
        _: &Snapshot,
        _: &BTreeMap<SymbolId, SymbolVersion>,
    ) -> BTreeMap<SymbolId, SymbolVersion> {
        BTreeMap::new()
    }
    fn classify_compat(&self, _: &Contract, _: &Contract) -> CompatClass {
        CompatClass::Unknown
    }
    fn impacted(&self, _: &Snapshot, _: &SymbolId) -> BTreeSet<SymbolId> {
        BTreeSet::new()
    }
    fn validate_scoped(&self, _: &Snapshot, _: &BTreeSet<SymbolId>) -> Result<(), Vec<Diagnostic>> {
        Ok(())
    }
    fn project_container(
        &self,
        _: &Snapshot,
        _: &ContainerId,
    ) -> Result<ProjectedContainer, String> {
        Err("unused".into())
    }
    fn import_files(&self, root: &str, paths: &[String]) -> Result<Snapshot, String> {
        let path = &paths[0];
        let content =
            std::fs::read_to_string(PathBuf::from(root).join(path)).map_err(|e| e.to_string())?;
        Ok(Self::import(path, &content))
    }
    fn parse_in_memory(&self, path: &str, content: &str) -> Result<Snapshot, InMemoryParseError> {
        if self.in_memory {
            Ok(Self::import(path, content))
        } else {
            Err(InMemoryParseError::RequiresDisk)
        }
    }
    fn is_public(&self, symbol: &SymbolVersion) -> bool {
        symbol.visibility == "exported"
    }
    fn is_test(&self, symbol: &SymbolVersion) -> bool {
        symbol.body.starts_with("test")
    }
    fn skipped_test_markers(&self, symbol: &SymbolVersion) -> usize {
        symbol.body.matches("skip").count()
    }
    fn test_probe_markers(&self) -> Vec<String> {
        vec!["test".into()]
    }
}

#[test]
fn overlay_forwards_parse_in_memory_and_the_per_symbol_hooks() {
    let overlay = MarkdownOverlay::new(Box::new(Lines { in_memory: true }), MarkdownAdapter::new());
    for (path, content) in [("docs/guide.md", DOC), ("a.line", "one\ntest skip skip\n")] {
        let in_memory = overlay.parse_in_memory(path, content).unwrap();
        assert_eq!(
            in_memory,
            import_from_disk(&overlay, path, content),
            "{path}"
        );
    }
    let code = overlay
        .parse_in_memory("a.line", "one\ntest skip skip\n")
        .unwrap();
    let line = |i: usize| &code.symbols[&format!("ctr_a.line#{i}")];
    assert!(overlay.is_public(line(0)));
    assert!(!overlay.is_test(line(0)) && overlay.is_test(line(1)));
    assert_eq!(overlay.skipped_test_markers(line(1)), 2);
    assert!(overlay.has_skipped_test(line(1)));
    assert_eq!(overlay.test_probe_markers(), ["test"]);
    let docs = overlay.parse_in_memory("docs/guide.md", DOC).unwrap();
    for sv in docs.symbols.values() {
        assert_eq!(overlay.is_public(sv), sv.visibility == "public");
        assert!(!overlay.is_test(sv));
    }

    let disk_only =
        MarkdownOverlay::new(Box::new(Lines { in_memory: false }), MarkdownAdapter::new());
    assert_eq!(
        disk_only.parse_in_memory("a.line", "one\n"),
        Err(InMemoryParseError::RequiresDisk)
    );
    assert!(disk_only.parse_in_memory("docs/guide.md", DOC).is_ok());
}
