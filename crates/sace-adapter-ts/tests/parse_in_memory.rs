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
        "sace-ts-in-memory-{}-{}-{}",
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
    let adapter = sace_adapter_ts::TsAdapter::default();
    for (path, content) in [
        (
            "src/math.ts",
            "import { helper } from \"./helper\";\nimport lodash from \"lodash\";\n\nexport function add(a: number, b: number): number {\n  return helper(a) + b;\n}\n\nclass Box {\n  public get(): number { return add(1, 2); }\n  private hidden(): void {}\n}\n",
        ),
        (
            "test/math.test.js",
            "const { test } = require('node:test');\n\ntest('adds', () => {});\ntest.skip('later', () => {});\n",
        ),
        ("node_modules/x/index.ts", "export const skipped = 1;\n"),
        ("unselected/elsewhere.bin", "not this adapter's file\n"),
    ] {
        let in_memory = adapter.parse_in_memory(path, content).unwrap();
        assert_eq!(
            in_memory,
            import_from_disk(&adapter, path, content),
            "{path}"
        );
        if !path.starts_with("unselected") && !path.starts_with("node_modules") {
            assert!(!in_memory.symbols.is_empty(), "{path}");
        }
    }
}

#[test]
fn class_projection_preserves_source_bytes_before_and_after_method_edit() {
    let source = r"/** A café cache keyed by order ID. */
export class OrderCache {
  private readonly orders = new Map<string, string>();

  /** Seed the cache. */
  constructor(id: string, order: string) {
    this.orders.set(id, order);
  }

  /** Read by ID, with an optional fallback. */
  public get(id: string): string | undefined;
  public get(id: string, fallback: string): string;
  public get(id: string, fallback?: string): string | undefined {
    return this.orders.get(id) ?? fallback;
  }

  private normalize(id: string): string {
    return id.trim();
  }

  /** Refresh one order. */
  public async refresh(id: string, load: () => Promise<string>): Promise<void> {
    this.orders.set(this.normalize(id), await load());
  }

  public clear(): void {
    this.orders.clear();
  }
}
";
    let path = "src/order-cache.ts";
    let adapter = sace_adapter_ts::TsAdapter::default();
    let mut snapshot = import_from_disk(&adapter, path, source);
    let container_id = snapshot
        .containers
        .values()
        .find(|container| container.path_meta == path)
        .unwrap()
        .container_id
        .clone();
    let assert_projection = |snapshot: &sace_model::Snapshot, expected: &str| {
        let projected = adapter.project_container(snapshot, &container_id).unwrap();
        let output = &projected.files[path];
        assert!(!output.contains("__sace_ts_method"));
        assert_eq!(output.lines().count(), expected.lines().count());
        assert_eq!(output.as_bytes(), expected.as_bytes());

        let methods: Vec<_> = snapshot
            .symbols
            .values()
            .filter(|symbol| symbol.kind == "method")
            .collect();
        assert_eq!(methods.len(), 5);
        for method in methods {
            let entry = projected.maps[path]
                .iter()
                .find(|entry| entry.symbol_id.as_ref() == Some(&method.symbol_id))
                .unwrap();
            let start = expected.find(&method.body).unwrap();
            assert_eq!(entry.start_byte, start, "{}", method.display_name);
            assert_eq!(entry.end_byte, start + method.body.len());
        }
    };
    assert_projection(&snapshot, source);

    let edited_method = snapshot
        .symbols
        .values_mut()
        .find(|symbol| symbol.display_name == "OrderCache.normalize")
        .unwrap();
    edited_method.body = edited_method
        .body
        .replace("return id.trim();", "return id.trim().toLowerCase();");
    edited_method.rehash();
    let expected = source.replace("return id.trim();", "return id.trim().toLowerCase();");
    assert_projection(&snapshot, &expected);
}
