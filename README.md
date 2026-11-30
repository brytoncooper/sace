# SACE: Symbol-Addressed Code Engine

SACE (pronounced "sayce") is a language-agnostic, content-addressed MVCC database for code. Swarms of AI agents read, edit, typecheck, commit, and N-way merge symbols concurrently against a single embedded SQLite WAL database, without Git worktrees or file-level merge conflicts.

SACE stores every symbol (function, type, class, constant) as an immutable SHA-256 object with typed dependency edges. Files and Git branches project strictly one-way from the graph.

## Outcomes So Far

We verified the core protocol, workspace DAG, 3-tier Rust validator, networked transaction server, VM delta bundles, and SQLite WAL read pool in Quint and Lean 4, implemented the engine and multi-repo HTTPS/mTLS server (`sace-server`) in Rust with TypeScript 7 (`tsgo`), Python 3, Rust (`direct rustc` + warm `rust-analyzer`), PHP / Laravel (`nikic/php-parser` + optional PHPStan/Larastan), and built-in pure-Rust Markdown / Cursor Rules (`.md`/`.mdc`) adapters, and tested it live against real production codebases (a **61,477-file Nx monorepo**, a **39,101-file Rust workspace**, and real **Laravel 12/13** codebases).

| Metric | Measured Result |
|---|---|
| 5-agent concurrent swarm throughput (live `tsgo --api` + SQLite WAL) | **`668.0 commits/s`** (`1.9 ms` p50, `7.3 ms` p95, `36.9 MiB` RSS across 5 servers) |
| Cold server boot (315,757-symbol Nx monorepo DB) | `51.7 ms` (`4.28 MiB` RSS) |
| `search_symbols` (FTS5 trigram across 315,757 symbols; BM25 `semantic`/`hybrid` over 5,006 symbols) | `0.78 ms` to `0.98 ms` exact; `0.20 ms` store / `0.59 ms` MCP semantic BM25 |
| `grep_graph` (contentless `head_bodies_fts` FTS5 trigram on 5,000 symbols) | `0.08 ms` to `0.20 ms` selective (`+5%` DB overhead) |
| `export_git` (`surgical` on 10,000 files / 50,000 symbols, 2 edited) | `132.5 ms` full-snapshot (`O(S)` grouped); `1.6 ms` via MCP (`O(k)` history walk `0.19 ms`) |
| Staged sparse-overlay `run_tests` (7,100 files + 612 MiB large blobs) | `52 ms` (`< 1 KiB` copied, zero `repo_root` mutation, no 50k-file / 512 MiB cap) |
| `list_containers` (B-tree prefix range across 61,477 files) | `1.85 ms` to `10.98 ms` |
| `callers` (covering reverse-edge index + `Unresolved` coverage reporting) | `18.1 ms` |
| Warm `tsgo --api` scoped validation (monorepo mode) | `1.1 ms` to `4.0 ms` (`3.1 ms` in monorepo mode) |
| Rust adapter warm validation (`adapters/rs`, fixture / `sace-engine`) | `ra`: `1 ms` / `12 ms` checker; direct `rustc`: `20 ms` / `60 ms` checker (`StaticSound`); `hybrid` reject: `1 ms` / `12 ms` |
| Full Rust monorepo import & cold boot (`recnepspencer/worth`, 39,101 `.rs` files / 172 MB) | `41 s` adapter import (`77 s` end-to-end with SQLite + FTS5); `4.2 ms` cold boot; `44 ms` warm write; `49 ms` closure `rebase_tx`; `9.2 ms` surgical export |
| Atomic polyglot commit (Rust + TypeScript + Python, warm) | `~36 ms` (`rustc` + `tsgo` + Python + cross-language contract check) |
| PHP / Laravel 12/13 adapter (`adapters/php`, `laravel/framework` 1,500 files / 14,845 symbols incl. 13,232 methods; 5,000-file Laravel benchmark) | Byte-for-byte round-trip, 0 false validation errors, universal route discovery (`7,001` routes), `164 MB` peak import RSS, `.blade.php` excluded |
| Built-in Markdown & Cursor Rules adapter (`crates/sace-adapter-md`, `--adapter markdown=builtin`) | Section & `.mdc` frontmatter symbols, doc-to-code `callers`, byte-for-byte round-trip across all repo `.md` docs, 3-mode downward link ratchet |
| Networked HTTPS/mTLS server (`sace-server`, 50-client real-TLS swarm E2E) | 35 concurrent readers + 15 same-file writers pass 60/60 consecutive runs; durable MCP leases, O(k) delta two-phase `CompilerPool` (`2.0 ms` Phase 2 median on 5k symbols, `162 KB` flat WAL vs `4.18 MB` full), unified SSE, live reload, `/metrics` RSS/CPU |
| Quint model checking (`models/`) | **375/375 checks passing** (19 models, 122 planted bugs caught) |
| Lean 4 unbounded proofs (`proofs/`) | **42 build jobs, 20 `.lean` files, zero `sorry`** |
| Automated tests (`cargo test --workspace` + adapters + fuzz) | **333/333 workspace tests** (+ 58 `adapters/rs`, 18 `adapters/ts`, 9 `adapters/py`, 143 `adapters/php`, 3 `fuzz` = **564 total**) |

## Quick Start

Build the TypeScript 7 (`tsgo`) adapter and launch the local MCP stdio server against any TypeScript repository:

```bash
cd adapters/ts && npm install && npm run build && cd ../..
cargo run --release -p sace-mcp -- \
  --db ./repo.sace.db \
  --adapter-cmd node \
  --adapter-arg adapters/ts/dist/index.js \
  --import ./path/to/your/repo \
  --cache-cap 32
```

Add `sace-mcp` to any MCP client (Claude Desktop, Cursor, T3 Code):

```json
{
  "mcpServers": {
    "sace": {
      "command": "/abs/path/to/target/release/sace-mcp",
      "args": [
        "--db", "/abs/path/to/repo.sace.db",
        "--adapter-cmd", "node",
        "--adapter-arg", "/abs/path/to/adapters/ts/dist/index.js",
        "--import", "/abs/path/to/your/repo",
        "--cache-cap", "32"
      ]
    }
  }
}
```

### Polyglot repositories (one server, one DB, every language)

Repeat `--adapter <lang>=<cmd>[,<arg>...]` (or `<lang>=["cmd","arg",...]` when an argument contains a comma). The routes sit behind `RouterAdapter` (`crates/sace-engine/src/router.rs`). Each language's adapter sees only its own containers. A symbol in a language with no adapter fails closed.

```bash
cargo run --release -p sace-mcp -- --db ./repo.sace.db --import ./repo \
  --adapter typescript=node,adapters/ts/dist/index.js \
  --adapter rust=adapters/rs/target/release/sace-adapter-rs \
  --adapter python=python3,-B,adapters/py/sace_adapter_py.py \
  --adapter php=php,adapters/php/bin/sace-adapter-php \
  --adapter markdown=builtin
```

### Multi-repo HTTPS/mTLS network server (`sace-server`)

For remote or VM-based agent swarms, `sace-server` serves multiple isolated per-repo SQLite WAL databases over pure-Rust HTTPS/mTLS (`rustls`/`ring`) with scoped Bearer tokens, RBAC, durable lease-backed transactions, parallel compiler pools, MCP Streamable HTTP, REST, SSE commit feeds, `O(k)` VM delta bundles, Prometheus `/metrics`, and a `proxy` subcommand for stdio MCP clients:

```bash
cargo build --release -p sace-server
sace-server repo register --data-dir ./sace-data --id myapp --root ./laravel-app --adapter php=php,adapters/php/bin/sace-adapter-php --import
sace-server token create --data-dir ./sace-data --agent agent-1 --role commit --repo myapp
sace-server serve --data-dir ./sace-data --bind 127.0.0.1:8443 --cert cert.pem --key key.pem
sace-server proxy --url https://127.0.0.1:8443/v1/repos/myapp/mcp --ca ca.pem   # reads $SACE_TOKEN
```

**Cross-language contracts** (`crates/sace-engine/src/cross_lang.rs`) bind a producer record type in one language to consumers in others, using a comment that native compilers ignore:

```rust
// @sace-contract QuoteResponse producer
pub struct QuoteResponse { pub quote_id: String, pub total_cents: i64 }
```

```ts
export interface QuoteResponse {
  // @sace-contract QuoteResponse consumer   (TS: put the directive inside the braces)
  quote_id: string;
  total_cents: number;
}
```

```python
# @sace-contract QuoteResponse consumer
@dataclass
class QuoteResponse:
    quote_id: str
    total_cents: int
```

- **Syntax:** `<Name>` is case-sensitive and matches `[A-Za-z0-9_.:/-]+`. The role is `producer` (the default) or `consumer`. Put exactly one space after `@sace-contract`, and put the directive in the declaration's body, not its `doc`. Anything else is rejected as a malformed directive.
- **Edges:** each consumer gets an `EdgeKind::CrossLangContract` edge to the producer. `callers`, the reverse-edge index and the Phase 1/2 commit guards therefore all see cross-language dependents.
- **Rejected commits:** the commit is rejected, with the diagnostic anchored to the consumer's field line, when:
  - the producer drops or renames a field a consumer requires;
  - a field's type changes incompatibly;
  - a field the consumer requires becomes optional in the producer;
  - a consumer has no producer;
  - a contract has two producers;
  - a tagged type can't be read as a record.
- **Atomic updates:** a producer and all of its consumers can be changed together in one transaction.

**Boundary bridges** (`crates/sace-engine/src/bridges.rs`) link protocol endpoints across languages with no annotation at all. Adapters append `provides <key>` / `consumes <key>` lines to contract surfaces; the engine adds built-in TypeScript / JavaScript rules, SQL string-literal scanning and the repo's own rules. Every consumer of a key gets a `CrossLangContract` edge to every provider, so `callers`, `impact` and `slice_pr` cross the boundary:

| Key | Providers | Consumers |
|---|---|---|
| `http:<VERB>:<path>` | Laravel route tables, Axum / Actix / Rocket, FastAPI / Flask / Django, Express / Fastify / Hono / NestJS | TypeScript `fetch` / `axios` / `HttpClient` calls |
| `sql:table:<t>`, `sql:col:<t>.<c>` | SQL `CREATE TABLE` / `CREATE VIEW` / `ALTER TABLE` | SQL string literals in Rust, Python and TypeScript / JavaScript |
| `env:<NAME>` | `.env.example`, compose `environment:`, workflow `env:`, Dockerfile `ENV` | `std::env::var` / `env!`, `os.environ` / `os.getenv`, `process.env` / `import.meta.env` |
| `event:<topic>`, `script:<runner>:<name>`, `contract:<name>` | repo rules | repo rules |

Repo-specific bridges live in `.sace/bridges.toml`, matched by a linear prefix scanner (no regular expressions):

```toml
[[rule]]
name = "bus-publish"
languages = ["typescript"]    # optional filter
role = "consumes"             # or "provides"
kind = "event"                # http | sql | env | event | script | contract
prefix = "eventBus.publish("  # or prefixes = [...]; `{method}` expands `methods`
quote = true                  # first string literal (default); false = identifier
```

A malformed rules file is rejected on commit with a diagnostic on the offending rule, and applies no rules. Every symbol a repo rule matches also gets an edge to that rule, so `callers` on a rule lists what it binds.

**Instant body grep:** `grep_graph` uses an FTS5 trigram index on live HEAD bodies (`head_bodies_fts`, contentless with `detail=none`: about 5% of the database at 5,000 symbols). The index is updated in O(k) inside every delta-commit transaction. Patterns shorter than 3 characters, and historical snapshots, use the streaming scan instead. Results are re-checked with an exact, case-sensitive `contains`.

## Three-Ring Isolation (Why Adapters Don't Become an Endless Treadmill)

SACE separates the codebase into three rings with different rates of change (see [docs/MAINTENANCE_SURFACE.md](./docs/MAINTENANCE_SURFACE.md) for the full inventory):

- **Ring 0 (~55% — Frozen Substrate & Proofs):** `sace-model`, `sace-engine`, `sace-store-sqlite`, `sace-git`, `sace-mcp`, `sace-server`, `models/` (Quint), and `proofs/` (Lean 4). Zero language or framework knowledge.
- **Ring 1 (~42% — Thin Language Adapters):** Compiler-backed sidecars (`ts`, `rs`, `php`, `py`) and built-ins (`md`, `html`, `css`, `sql`, `config`). Each delegates to official parsers/compilers (`typescript`, `rustc`/`syn`, `php-parser`/`phpstan`, Python `ast`/`pyright`) so most language updates come from upstream version bumps.
- **Ring 2 (~3% — Frameworks & Test Runners):** Cross-language protocol keys (`http:`, `sql:`, `env:`, `event:`, `script:`), repo-local `.sace/bridges.toml` rules, runtime call-edge harvesting (`ObservedRuntime`), and affected-test narrowing. Isolated as data so new frameworks do not require core engine changes.

## Documentation

| Document | Contents |
|---|---|
| [docs/GOALS_AND_ROADMAP.md](./docs/GOALS_AND_ROADMAP.md) | Project goals, non-goals, measured outcomes, and next milestones |
| [ARCHITECTURE.md](./ARCHITECTURE.md) | Rust crate DAG and the invariants it enforces (start here for code) |
| [docs/ARCHITECTURE.md](./docs/ARCHITECTURE.md) | Three-layer design, delta-snapshot storage, indexing, and sync model |
| [docs/MAINTENANCE_SURFACE.md](./docs/MAINTENANCE_SURFACE.md) | 3-ring isolation model and per-adapter / per-framework maintenance inventory |
| [docs/VERIFICATION.md](./docs/VERIFICATION.md) | Quint models, Lean 4 proofs, bugs caught, and test layers |
| [docs/TESTING_AND_SPEED.md](./docs/TESTING_AND_SPEED.md) | Fast inner-loop builds, `nextest`, `cargo-mutants`, and `cargo-fuzz` |
| [docs/MCP_SETUP.md](./docs/MCP_SETUP.md) | Persistent `sace-server` and Streamable HTTP MCP setup for Claude Code, Cursor, Codex, and Antigravity |
| [docs/GITHUB_WORKFLOW.md](./docs/GITHUB_WORKFLOW.md) | Public GitHub collaboration: pulling teammates' PRs into a running swarm, resolving conflicts, and exporting PRs |
| [docs/WRITING_AN_ADAPTER.md](./docs/WRITING_AN_ADAPTER.md) | Contributor guide for building built-in Rust or stdio JSON-RPC language adapters |
| [CONTRIBUTING.md](./CONTRIBUTING.md) | Maintainers, `cargo xtask ci`, strict lint rules, local verification commands, and PR guidelines |
| [SACE-v2-spec.md](./SACE-v2-spec.md) | Full v3.0 technical protocol specification |

## Repository Map

| Path | Role | Details |
|---|---|---|
| [`crates/`](./crates/README.md) | Rust workspace: `sace-model`, `sace-engine`, `sace-store-sqlite`, `sace-adapter-stdio`, built-in adapters (`md`, `css`, `html`, `config`, `sql`), `sace-git`, MCP server (`sace-mcp`), HTTPS/mTLS server (`sace-server`), DST & swarm harness (`sace-sim`) | [crates/README.md](./crates/README.md) |
| [`adapters/ts/`](./adapters/ts/README.md) | Adapter #1: TypeScript 7 (`tsgo --api` warm daemon + `tsc` fallback) | [adapters/ts/README.md](./adapters/ts/README.md) |
| [`adapters/py/`](./adapters/py/README.md) | Adapter #2: Pure Python 3 stdlib adapter (`DynamicPartial` soundness) | [adapters/py/README.md](./adapters/py/README.md) |
| [`adapters/rs/`](./adapters/rs/README.md) | Adapter #3: Rust adapter (`direct rustc`, warm `rust-analyzer`, `hybrid`, `cargo` fallback) | [adapters/rs/README.md](./adapters/rs/README.md) |
| [`adapters/php/`](./adapters/php/README.md) | Adapter #4: PHP / Laravel 10–13 adapter (`nikic/php-parser` + optional PHPStan/Larastan) | [adapters/php/README.md](./adapters/php/README.md) |
| [`fuzz/`](./fuzz/README.md) | Standalone `cargo-fuzz` targets for JSON-RPC framing and zstd blob decoding | [fuzz/README.md](./fuzz/README.md) |
| [`models/`](./models/README.md) | Fast exhaustive Quint models and planted-bug suite (375/375 checks) | [models/README.md](./models/README.md) |
| [`proofs/`](./proofs/README.md) | Unbounded Lean 4 proofs over an abstract `LanguageAdapter` boundary | [proofs/README.md](./proofs/README.md) |

## Run Everything Locally

```bash
# Everything CI runs: fmt, clippy -D warnings (pedantic), TS adapter build, all Rust tests,
# Lean 4 lake build + zero-sorry scan. Add --quint for the Quint suite. See CONTRIBUTING.md.
cargo xtask ci

# Rust core, 150-seed DST, proptest, tsgo differential check, live MCP stdio E2E
cargo test --workspace

# Lean 4 unbounded proofs (~3s)
cd proofs && lake build && cd ..

# Quint exhaustive verification suite (~4.5m)
cd models && npm install && ./check.sh all
```
