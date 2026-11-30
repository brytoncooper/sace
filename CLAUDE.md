# Claude Code Guidance

Follow [`AGENTS.md`](./AGENTS.md) and [`CONTRIBUTING.md`](./CONTRIBUTING.md) for all work in this repository.

Key reminders:
- Claim issues by commenting on GitHub before starting work.
- Core protocol/storage/concurrency changes require Quint (with planted bugs), Lean 4 (zero `sorry`), and DST coverage.
- Run `cargo xtask ci` (and relevant adapter tests under `adapters/`) before opening or updating a PR.
- Keep `sace-model` and `sace-engine` language-agnostic and `unsafe`-free.
