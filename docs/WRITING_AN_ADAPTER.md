# Writing a SACE Language Adapter

Every language and file format in SACE plugs into the same `LanguageAdapter` trait (`crates/sace-engine/src/adapter.rs`). The core engine (`sace-model`, `sace-engine`, `sace-store-sqlite`, `sace-server`) stays 100% language-agnostic.

## Choosing Built-In Rust vs. Stdio Sidecar

| Adapter Style | When to Use | Reference Implementation |
|---|---|---|
| **Built-in pure-Rust crate** (`--adapter <lang>=builtin`) | Formats with fast, self-contained Rust parsers (Markdown, CSS/SCSS/Less, HTML/SVG, JSON/TOML/YAML, SQL, GraphQL, Protobuf, Prisma, HCL). Zero extra processes, ~0 MB RAM overhead. | `crates/sace-adapter-md/` |
| **Stdio JSON-RPC sidecar** (`--adapter <lang>=prog,arg...`) | Languages with an official compiler or parser in their own ecosystem (TypeScript/JS via `tsgo`, Rust via `rustc`/`rust-analyzer`, PHP via `nikic/php-parser`, Swift, Kotlin, Go, C#, Dart, Lean 4, Quint). | `adapters/rs/`, `adapters/ts/`, `adapters/php/`, `adapters/py/` |

## The Adapter Contract

Whether built-in or stdio JSON-RPC (one JSON line per request/reply over stdin/stdout, see `crates/sace-adapter-stdio/src/lib.rs`), an adapter implements:

1. **`import_repo` / `extract`:** Walk files cleanly (respecting `.gitignore` and skipping `node_modules`, `vendor`, `target`, `dist`, `.git`), split each file into a `Container` and addressable `SymbolVersion`s (`sym_ver: 0`), extract `doc` comments, and emit `DependencyEdge`s (`Calls`, `TypeRef`, `Implements`, `Imports`, `Unresolved`).
2. **`analyze_symbol`:** Given an overlay `Snapshot` and one edited `SymbolVersion`, re-extract its `refs`, canonical `Contract` (signature/type/exports excluding body), and `doc`.
3. **`validate_scoped`:** Given an overlay `Snapshot` and `to_check: BTreeSet<SymbolId>`, project the snapshot into an isolated mirror (never mutating `repo_root`), run the language's parser/typechecker, and return symbol-attributed `Diagnostic`s (exact `symbol_id` and 1-based line relative to the symbol). Fail closed on config or compiler crashes.
4. **`project_container`:** Deterministically render a `Container` and its live ordered `members` back into valid source text. Untouched symbols should round-trip byte-for-byte.
5. **`compute_derived_writes` & `impacted`:** Optional derived symbol updates and reverse-impact overrides (defaulting to edge-based impact).
6. **Optional enhancements:**
   - `rename_symbol_body`: token-aware identifier renaming (skips strings and comments).
   - `plan_move_containers`: atomic bulk file/namespace move plans (see `adapters/php/src/Mover.php`).
   - mtime-tracked manifest auto-refresh (`Cargo.toml`, `composer.json`, `tsconfig.json`, `Package.swift`, `go.mod`) so config changes apply without restarting `sace-server`.

## Required Test Bar for Every New Adapter

1. **Import & round-trip fidelity:** Import a real multi-file fixture, project every container, and verify valid syntax and byte-exact untouched files.
2. **Concurrent same-file edits:** Two transactions editing separate symbols in the same container both commit with 0 conflicts.
3. **Fail-closed validation:** Syntax errors, type errors, and breaking signature changes are rejected before commit with exact `symbol_id` and line numbers.
4. **Export & re-import:** `export_git` produces a clean compiling tree that re-imports with 0 diagnostics.
5. **Lifecycle hygiene (sidecars):** Exiting stdin EOF or SIGTERM cleans up temp mirrors and child processes without leaking zombies.
