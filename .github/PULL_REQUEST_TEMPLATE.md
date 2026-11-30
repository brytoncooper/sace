# Summary

<!-- First line: one clear sentence describing what this PR adds or fixes. -->

Fixes #<!-- or "Part of #N" if partial; make sure you claimed the issue by commenting before starting -->



## What Changed

<!-- Keep it short and explain why the change is this wide and no wider. -->



## Proofs & Tests

- [ ] Core protocol/storage/concurrency change: updated **Quint** model + planted negative bug, **Lean 4** proof (zero `sorry`), and **DST** test (or N/A)
- [ ] Added unit / regression / E2E tests covering the new behavior or bug fix
- [ ] No existing tests were weakened, skipped, or removed



## Verification

<!-- List exact commands that ran and passed, plus anything that did NOT run. Never report an unrun check as passed. -->

- [ ] `cargo xtask ci`
- [ ] Touched adapter suite(s) (`adapters/rs`, `adapters/ts`, `adapters/py`, `adapters/php`)
