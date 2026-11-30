# Agent Rules for SACE

Read [`CONTRIBUTING.md`](./CONTRIBUTING.md) and [`docs/ARCHITECTURE.md`](./docs/ARCHITECTURE.md) before making non-trivial changes. These rules apply to every AI coding agent working in this repository.

## 1. Before You Start

1. **Claim the issue first:** Check open and closed PRs for `#N`, then post a short comment on the issue (for example, `Working on this.`) before writing code. Do not duplicate an issue with a live claim.
2. **Use SACE when available:** If `sace-server` MCP is configured, read, search, edit, and commit through SACE instead of creating duplicate Git worktrees. See [`docs/MCP_SETUP.md`](./docs/MCP_SETUP.md).
3. **Commit small compiling slices:** Commit one coherent, compiling vertical layer at a time (~3-10 symbols) rather than holding 40+ symbols in one transaction.

## 2. Prove It (Do Not Ship and Hope)

1. **Core changes require Quint + Lean 4 + DST:** Any change to commit semantics, concurrency, branching, merge, GC, storage durability, or auth must include a Quint model + planted negative bug (`models/`), an unbounded Lean 4 proof with zero `sorry`/`admit`/custom axioms (`proofs/SACE/`), and a deterministic simulation test (`crates/sace-sim/tests/it/`).
2. **Every bug fix needs a failing-before regression test.** Crash/parser fixes must add the trigger input to hostile-input or fuzz tests.
3. **Never weaken, delete, or `#[ignore]` tests** to make CI pass.
4. **Report honestly:** Run `cargo xtask ci` plus the suites for every adapter you touch. State exactly what ran and what did not; never report an unrun check as passed.

## 3. Hard Codebase Boundaries

- `unsafe_code = "forbid"`, pedantic Clippy `-D warnings`, no `unwrap`/`expect`/`panic`/`todo`/`unimplemented`/`wildcard_imports` in production code.
- Keep `sace-model` and `sace-engine` 100% language-agnostic. Put language logic behind `LanguageAdapter` ([`docs/WRITING_AN_ADAPTER.md`](./docs/WRITING_AN_ADAPTER.md)) and register any new adapter, framework bridge, or test runner in [`docs/MAINTENANCE_SURFACE.md`](./docs/MAINTENANCE_SURFACE.md).
- Keep `rusqlite` and `zstd` strictly inside `crates/sace-store-sqlite` (`deny.toml`).
- **Minimal dependencies:** Strongly prefer stdlib and existing workspace crates over adding new third-party dependencies. Never add a crate without justifying why stdlib is insufficient; any approved dependency must be permissive (MIT, Apache-2.0, BSD, ISC, Zlib, Public Domain). Never read or copy GPL/LGPL/AGPL code.
- Never commit secrets, personal details, `.claude/`, `.cursor/`, or scratch files, never pass `--no-verify`, and do not edit `.github/workflows/` inside feature PRs.
