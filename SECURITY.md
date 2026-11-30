# Security Policy

Please **do not** open a public GitHub issue for security vulnerabilities.

Report vulnerabilities privately using **GitHub Private Vulnerability Reporting** (`Security -> Advisories -> Report a vulnerability` on `brytoncooper/sace`) or email the maintainer directly at `git@brytoncooper.com`.

Include a clear description of the issue, reproduction steps or a minimal proof of concept, and which component is affected.

## Security Boundaries in Scope

- **`sace-server` authentication, RBAC, and TLS/mTLS:** token scoping, role enforcement (`read`, `commit`, `admin`), session/lease isolation, and rate limiting.
- **`run_tests` sandbox isolation:** ensuring test commands cannot mutate `repo_root` or escape their ephemeral sandbox via symlinks or build-output directories.
- **Adapter process & parser safety:** untrusted repository imports, JSON-RPC framing, zstd decompression bombs, and path-traversal guards in `sace-git` and language adapters.

Never commit tokens, private keys, certificates, or personal details into source code, tests, fixtures, or logs.
