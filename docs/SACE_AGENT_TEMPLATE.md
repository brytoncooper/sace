## Use SACE for agent work

- Start agents in the existing project workspace. Select shared or local workspace mode in the agent harness.
- Use the project's SACE MCP endpoint for repository reads, searches, edits, tests, and commits. Never create a Git worktree or ask the harness for worktree isolation.
- Create a shared SACE branch from `origin-main` with `create_branch`, or use the branch assigned by your lead. Pass its name to `begin_tx` and read the transaction with its `tx_id`.
- Assign parallel agents different symbols or modules on that branch. Use `stage_batch`, check `diff_tx`, and run `run_tests` against the staged transaction.
- Use `rebase_tx` if the branch moves, resolve any reported symbol conflicts, and commit a small, coherent slice. Export to Git when opening a pull request.
