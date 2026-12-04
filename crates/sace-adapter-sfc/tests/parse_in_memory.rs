//! `parse_in_memory` returns exactly what `import_files` returns for a scratch root holding only
//! that file (same containers, symbols, ids and snapshot id), without touching disk.

#![allow(
    clippy::unwrap_used,
    reason = "test-crate helpers (not only #[test] fns) abort on setup failure by design; \
              clippy.toml's allow-*-in-tests only covers #[test]/#[cfg(test)] items"
)]

use sace_adapter_sfc::SfcAdapter;
use sace_engine::{InMemoryParseError, LanguageAdapter};
use std::path::{Path, PathBuf};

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
) -> Result<sace_model::Snapshot, String> {
    let dir = Scratch(std::env::temp_dir().join(format!(
        "sace-sfc-in-memory-{}-{}-{}",
        std::process::id(),
        NEXT_SCRATCH.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        path.replace(['/', '.'], "_")
    )));
    let _ = std::fs::remove_dir_all(&dir.0);
    let file = dir.0.join(path);
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, content).unwrap();
    adapter.import_files(&dir.0.to_string_lossy(), &[path.to_string()])
}

#[test]
fn parse_in_memory_matches_a_one_file_import() {
    let adapter = SfcAdapter::new();
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../adapters/sfc/fixtures");
    for (dialect, file) in [
        ("vue", "Parent.vue"),
        ("svelte", "Child.svelte"),
        ("astro", "Parent.astro"),
    ] {
        let content =
            std::fs::read_to_string(fixtures.join(dialect).join("valid").join(file)).unwrap();
        let path = format!("src/components/{file}");
        let in_memory = adapter.parse_in_memory(&path, &content).unwrap();
        assert!(!in_memory.symbols.is_empty(), "{path}");
        assert_eq!(
            Ok(in_memory),
            import_from_disk(&adapter, &path, &content),
            "{path}"
        );
    }
    let unserved = adapter
        .parse_in_memory("src/main.ts", "export {}\n")
        .unwrap();
    assert_eq!(
        Ok(unserved),
        import_from_disk(&adapter, "src/main.ts", "export {}\n")
    );
    assert_eq!(
        adapter.parse_in_memory("src/../Up.vue", "<template/>"),
        Err(InMemoryParseError::Failed(
            "unsafe SFC import path `src/../Up.vue`".into()
        ))
    );
}

#[test]
fn exported_and_public_symbols_are_public() {
    let adapter = SfcAdapter::new();
    let content = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../adapters/sfc/fixtures/vue/valid/Child.vue"),
    )
    .unwrap();
    let snapshot = adapter.parse_in_memory("Child.vue", &content).unwrap();
    for symbol in snapshot.symbols.values() {
        assert_eq!(
            adapter.is_public(symbol),
            matches!(symbol.visibility.as_str(), "export" | "exported" | "public"),
            "{symbol:?}"
        );
    }
}
