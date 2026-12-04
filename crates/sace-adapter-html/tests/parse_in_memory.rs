//! `parse_in_memory` returns exactly what `import_files` returns for a scratch root holding only
//! that file (same containers, symbols, ids and snapshot id), without touching disk.

#![allow(
    clippy::unwrap_used,
    reason = "test-crate helpers (not only #[test] fns) abort on setup failure by design; \
              clippy.toml's allow-*-in-tests only covers #[test]/#[cfg(test)] items"
)]

use sace_engine::LanguageAdapter;
use std::path::PathBuf;

/// Tests of one binary run in parallel: every scratch root gets its own directory.
static NEXT_SCRATCH: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn import_from_disk(
    adapter: &dyn LanguageAdapter,
    path: &str,
    content: &str,
) -> sace_model::Snapshot {
    let dir = Scratch(std::env::temp_dir().join(format!(
        "sace-html-in-memory-{}-{}-{}",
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

#[test]
fn parse_in_memory_matches_a_one_file_import() {
    let adapter = sace_adapter_html::HtmlAdapter::new();
    for (path, content) in [
        (
            "pages/index.html",
            "<html><body><div id=\"x\">hi</div><p>two</p></body></html>\n",
        ),
        ("unselected/elsewhere.bin", "not this adapter's file\n"),
    ] {
        let in_memory = adapter.parse_in_memory(path, content).unwrap();
        assert_eq!(
            in_memory,
            import_from_disk(&adapter, path, content),
            "{path}"
        );
    }
    assert!(
        !adapter
            .parse_in_memory(
                "pages/index.html",
                "<html><body><div id=\"x\">hi</div><p>two</p></body></html>\n"
            )
            .unwrap()
            .symbols
            .is_empty()
    );
}

#[test]
fn public_visibility_is_the_adapters_own_vocabulary() {
    let adapter = sace_adapter_html::HtmlAdapter::new();
    let snapshot = adapter
        .parse_in_memory(
            "pages/index.html",
            "<html><body><div id=\"x\">hi</div><p>two</p></body></html>\n",
        )
        .unwrap();
    for symbol in snapshot.symbols.values() {
        assert_eq!(
            adapter.is_public(symbol),
            symbol.visibility == "public",
            "{symbol:?}"
        );
    }
    let mut symbol = snapshot.symbols.values().next().unwrap().clone();
    for (visibility, public) in [
        ("public", true),
        (" Public ", true),
        ("private", false),
        ("pub", false),
        ("", false),
    ] {
        symbol.visibility = visibility.into();
        assert_eq!(adapter.is_public(&symbol), public, "{visibility}");
    }
}
