## Use SACE for agent work

- Start agents in the existing project workspace. Use the project's SACE MCP endpoint for repository reads, searches, edits, tests, and commits. Never create a Git worktree or ask the harness for worktree isolation.
- Assign parallel agents by role or goal on one shared SACE branch. Do not partition by file or folder or pre-audit the work for collisions.
- Reuse existing symbols at HEAD and start with shared interfaces. Commit small compiling slices often so symbol-level MVCC and caller validation surface overlaps early.
- With `--profile sgp`, use `sgp` (Symbol Graph Protocol) with `tx.ref` set to the shared SACE branch and `auto_rebase: true`. Batch exploration, then run `edit`, `test`, and `commit` steps in one pipeline.
- With the other profiles, use the branch assigned by your lead or create one from `origin-main` with `create_branch`. Use `apply_edits` with `impacted_only: true` to stage and test changes before committing. If a branch update causes a conflict, use `rebase_tx` and resolve the reported symbol overlaps.
- After a parallel wave, run `diff_refs(from, to, seam_signals: true)` before `export_pr`. If `needs_consolidation` is true, have one agent review and update the flagged symbols and their callers. Export to Git when opening a pull request.
- In SGP, use a `diff` step with `from`, `to`, and `seam_signals: true` for the post-wave check. Use a client connected with `--profile core` for `export_pr` if your client only exposes `sgp`.

`sace up` and `sace connect` choose the profile from `--profile`, then `SACE_TOOL_PROFILE`, then `core`. Pass `--no-agent-md` to skip creating or updating `AGENTS.md` and `CLAUDE.md`.