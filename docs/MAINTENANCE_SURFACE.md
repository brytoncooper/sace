# SACE Maintenance Surface & 3-Ring Architecture

A common question about symbol-addressed tools is: *"If languages and frameworks keep evolving, does maintaining SACE turn into an endless treadmill?"*

SACE answers this by separating the repository into **three concentric rings** with sharply different rates of change. Roughly **55%** of the codebase has zero language or framework churn, **~42%** tracks slow language/compiler specs through thin official-compiler wrappers, and only **~3%** holds fast-moving framework or test-runner heuristics (which are isolated behind declarative config and runtime harvesting).

## The Three Rings

| Ring | What lives here | Approximate share | Churn rate | Upstream trigger |
|---|---|---:|---|---|
| **Ring 0: Frozen Substrate & Proofs** | `sace-model`, `sace-engine` (commit protocol, N-way causal merge, GC, staleness, impact, PR slicing, universal `Provides`/`Consumes` linker, downward ratchet), `sace-store-sqlite`, `sace-git`, `sace-mcp`, `sace-server`, `sace-sim`, `models/` (Quint), `proofs/` (Lean 4) | ~55% | **Zero** for language or framework releases | Only SACE's own concurrency, storage, or MCP protocol semantics |
| **Ring 1: Thin Language Adapters** | Sidecars (`adapters/ts`, `adapters/rs`, `adapters/php`, `adapters/py`, `adapters/go`, `adapters/quint`, `adapters/sfc`, `adapters/swift`) and built-ins (`sace-adapter-md`, `sace-adapter-html`, `sace-adapter-css`, `sace-adapter-sql`, `sace-adapter-config`, `sace-adapter-text`, `sace-adapter-hcl`) | ~42% | **Slow** (~1-2x/year per language) | New language syntax or compiler/parser major versions |
| **Ring 2: Framework & Runner Surface** | Declarative boundary rule packs (`.sace/bridges.toml`), route/template extractors, test-runner argument narrowing | ~3% | **Fastest** (isolated as data where possible) | New framework router/template APIs or test-runner CLI changes |

## Why This Avoids an M x N Explosion

1. **Delegation over re-implementation (Ring 1):** Compiler-backed adapters wrap each language's official parser and type-checker (`typescript`, `rustc`/`syn`/`rust-analyzer`, `nikic/php-parser`/`phpstan`, Python `ast`/`pyright`). Most language additions arrive automatically with an upstream dependency bump rather than custom parser rewrites.
2. **M + K boundary protocols instead of M x N pairwise bridges (Ring 2):** Cross-language relationships flow through a single generic `Provides`/`Consumes` linker in `crates/sace-engine/src/bridges.rs` over neutral boundary keys (`http:`, `sql:table:`, `sql:col:`, `env:`, `event:`, `script:`, `contract:`). Adding a new language or framework emits keys into that shared namespace without touching any other adapter.
3. **Declarative `.sace/bridges.toml` for long-tail frameworks:** Repositories with custom in-house routers, RPC wrappers, or event buses declare linear-time matching rules in `.sace/bridges.toml` instead of waiting for a SACE release.
4. **Runtime call-edge harvesting (`EdgeKind::ObservedRuntime`):** For dynamic languages where static analysis hits reflection or magic dispatch, `run_tests(record_runtime_edges: true)` harvests real `(caller -> callee)` transitions during test execution and feeds them into `callers`, `impact`, `graph_health`, and `list_unresolved`.
5. **Safe fallback for unadapted files:** Any file without a dedicated language adapter still lives cleanly in SACE via config/raw handling and lossless Git export.

---

## Ring 1 Maintenance Inventory (Language Adapters)

Every adapter must keep its entry below current when adding or updating upstream compiler/parser dependencies.

| Adapter | Location | Upstream Compiler / Parser | What can trigger an update | Primary Regression Suite |
|---|---|---|---|---|
| TypeScript / JavaScript | `adapters/ts` | `typescript` Compiler API (`tsgo` / `tsc`) | New TS syntax/declaration forms, `tsconfig.json` resolution flags (`rootDirs`, `moduleResolution`) | `npm --prefix adapters/ts test` + `sace-sim` (`ts_adapter`, `overloads`) |
| Rust | `adapters/rs` | `syn`, `cargo`, `rustc`, optional `rust-analyzer` | New Rust editions/syntax, Cargo JSON message schema changes, proc-macro/workspace changes | `cargo test --manifest-path adapters/rs/Cargo.toml` + `rs_adapter_e2e` |
| PHP | `adapters/php` | `nikic/php-parser`, `phpstan`, Composer autoload | New PHP syntax, PHPStan JSON diagnostic changes, PSR-4 / monorepo autoload conventions | `php adapters/php/tests/run.php` (`unit`, `mcp_e2e`, `move_e2e`) |
| Python | `adapters/py` | Python stdlib `ast`, optional `pyright` | New Python AST nodes across minor releases, Pyright CLI/JSON output changes | `python3 -I -B adapters/py/test_sace_adapter_py.py` + `py_adapter_e2e` |
| Go | `adapters/go` ([README](../adapters/go/README.md)) | Go stdlib `go/parser` / `go/ast` / `go/types` / `go/printer`, `go list -export` (validation mirror), `go test` | New Go syntax or `go/types` API across Go minor releases, `go list` JSON / export-data changes, `go.mod` / `go.work` / `toolchain` directive changes, `go test` flag changes | `go vet ./... && go test -race ./...` in `adapters/go` + `go_adapter_e2e` |
| Quint (`.qnt`) | `adapters/quint` ([README](../adapters/quint/README.md)) | `@informalsystems/quint` (in-process parser, name resolution, type / effect / mode checker; `quint typecheck` CLI fallback) | New Quint declaration / expression syntax, `@informalsystems/quint` library API or `QNT` error-code changes, `quint typecheck` / `quint test` CLI output changes | `npm --prefix adapters/quint test` + `sace-sim` (`quint_adapter`) |
| Vue / Svelte / Astro SFC (`.vue`, `.svelte`, `.astro`; languages `vue` / `svelte` / `astro`) | `adapters/sfc` ([README](../adapters/sfc/README.md)) | `typescript` Compiler API for `<script>` / frontmatter blocks; `vue-tsc` / `svelte-check` / `astro check` conventions for props | New SFC block syntax (Vue macros, Svelte runes / snippets, Astro directives), compiler major versions, props-declaration forms (`defineProps`, `$props()`, `interface Props`) | `npm --prefix adapters/sfc test` + `sfc_adapter_e2e` (fixtures in `adapters/sfc/fixtures/`) |
| Swift | `adapters/swift` ([README](../adapters/swift/README.md)) | Apple `swift-syntax` (`SwiftParser`, `600.0.0..<602.0.0`; zero-dependency lexer fallback with `SACE_SWIFT_ZERO_DEP=1`), SwiftPM `Package.swift` | New Swift syntax or `swift-syntax` major versions (they track compiler releases), XCTest / Swift Testing (`@Test`, `@Suite`) conventions, SwiftPM target-layout changes | `swift build` in `adapters/swift` + `swift_adapter_e2e` (fixture `adapters/swift/Tests/Fixtures/SamplePkg`; live `swift` checks skip without a toolchain) |
| Markdown | `crates/sace-adapter-md` | Pure-Rust std parser | Rarely (CommonMark / GFM heading & link rules) | `cargo test -p sace-adapter-md` |
| HTML / SVG / Templates | `crates/sace-adapter-html` | Pure-Rust std parser | Rarely (HTML5 + Angular/Blade template syntax) | `cargo test -p sace-adapter-html` |
| CSS / SCSS / Sass / Less | `crates/sace-adapter-css` | Pure-Rust std parser | New CSS at-rules / nesting syntax | `cargo test -p sace-adapter-css` |
| SQL | `crates/sace-adapter-sql` | Pure-Rust std parser | New DDL clauses across Postgres/MySQL/SQLite | `cargo test -p sace-adapter-sql` |
| Config (JSON/TOML/YAML/Env/CI) | `crates/sace-adapter-config` | Pure-Rust std parser | GitHub Actions / Compose / `.env.example` schema additions | `cargo test -p sace-adapter-config` |
| Generic Text / Passthrough (`.txt`, `.tmpl`, `.gotmpl`, `.nix`, `.nsi`, `.ini`, `.cfg`, `.csv`, ... or `SACE_TEXT_EXTENSIONS` globs; `--adapter text=builtin[:<pattern>,...]`) | `crates/sace-adapter-text` | None: lossless whole-file bytes (UTF-8 / NUL / 8 MiB guards, std-only glob matcher) | Rarely (new default extensions; registered as the router's fallback, so a configured specific adapter always keeps its files) | `cargo test -p sace-adapter-text` + `text_containers_e2e` |
| Terraform / HCL (`.tf`, `.tfvars`; `--adapter hcl=builtin`) | `crates/sace-adapter-hcl` | Pure-Rust std HCL2 parser (no third-party deps) | New HCL2 expression syntax or Terraform/OpenTofu block types (`moved`, `import`, `check`, `removed`) | `cargo test -p sace-adapter-hcl` (unit + `engine_e2e`) |

---

## Ring 2 Maintenance Inventory (Frameworks, Bridges & Test Runners)

Keep Ring 2 changes declarative (`.sace/bridges.toml` or data tables) whenever possible.

| Surface | Location | Frameworks / Tools Covered | Primary Regression Suite |
|---|---|---|---|
| Built-in TS/JS boundary rules | `crates/sace-engine/src/bridges.rs` | Express, Fastify, Hono, NestJS routes; `process.env` / `import.meta.env`; SQL string literals | `cargo test -p sace-engine` + `bridges_e2e` |
| HTTP client scanner | `crates/sace-engine/src/cross_lang.rs` (`http`) | `fetch`, `$fetch`, `ofetch`, `ky`, `got`, `useFetch`, `axios`, Angular `HttpClient` | `http_bridge_e2e` |
| Angular template bridge | `crates/sace-engine/src/cross_lang.rs` (`angular`) & `sace-adapter-html` | `.component.html` bindings, `@if`/`@for`/`@switch`/`@defer`/`@let`, `*ngIf`/`*ngFor`, component selectors | `cargo test -p sace-adapter-html` + `sace-engine` |
| SFC component props & templates | `adapters/sfc/src/` (`vue.ts`, `svelte.ts`, `astro.ts`, `check.ts`) | Vue `defineProps` / `defineEmits` / slots, Svelte `$props()` / `{#snippet}`, Astro `Astro.props` / `<slot>`; parent -> child prop checks | `npm --prefix adapters/sfc test` + `sfc_adapter_e2e` |
| Laravel framework facts | `adapters/php/src/` | `Route::*`, Policy dispatch, `__invoke`, Blade views, PSR-4 moves | `adapters/php/tests/` |
| Python / Rust framework routes & env | `adapters/py/sace_adapter_py.py`, `adapters/rs/src/bridges.rs` | FastAPI, Flask, Django; Axum, Actix, Rocket; `os.environ` / `std::env::var` | `test_sace_adapter_py.py`, `adapters/rs` tests, `bridges_e2e` |
<<<<<<< HEAD
| Affected-test narrowing | `crates/sace-mcp/src/test_runner.rs` & `crates/sace-engine/src/impact.rs` | `cargo test`, `pytest`, `node --test`, `phpunit`, `quint test` (`run` definitions), `vitest` (and wrapper scripts), `nx`, `xcodebuild test`, Gradle | `cargo test -p sace-mcp` + `cargo test -p sace-engine` |
=======
| Affected-test narrowing | `crates/sace-mcp/src/test_runner.rs` & `crates/sace-engine/src/impact.rs` | `cargo test`, `pytest`, `node --test`, `phpunit`, `swift test`, `vitest` (and wrapper scripts), `nx`, `xcodebuild test`, Gradle; `Package.swift` / `project.pbxproj` force full runs | `cargo test -p sace-mcp` + `cargo test -p sace-engine` + `swift_adapter_e2e` (Swift / `xcodebuild`) |
>>>>>>> b01dd67 (feat(adapters/swift): Swift language adapter with swift-syntax, SwiftPM & test impact (#11))
| Runtime call-edge tracers | `crates/sace-mcp/src/runtime_trace.rs` | Python `sys.setprofile` (neutral file:line -> symbol ingestor) | `graph_audit_e2e` |

## Adding to This Document

Whenever a PR introduces a new language adapter, framework extractor, or test-runner heuristic, update the corresponding table above and verify that Ring 0 crates (`sace-model`, `sace-engine`, `sace-store-sqlite`, `sace-git`, `sace-mcp`, `sace-server`) remain free of language-specific parsing logic.
