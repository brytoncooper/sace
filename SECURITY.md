# Security Policy

Please **do not** open a public GitHub issue for security vulnerabilities.

## Reporting a Vulnerability

Report vulnerabilities privately through [GitHub Private Vulnerability Reporting on `sace-dev/sace`](https://github.com/sace-dev/sace/security/advisories/new) (`Security -> Advisories -> Report a vulnerability` on `sace-dev/sace`).

If you cannot use GitHub Private Vulnerability Reporting, email the maintainer directly at `git@brytoncooper.com` as a fallback.

Include a clear description of the issue, reproduction steps or a minimal proof of concept, and which component is affected.

## Security Boundaries in Scope

- **`sace-server` authentication, RBAC, and TLS/mTLS:** token scoping, role enforcement (`read`, `commit`, `admin`), session/lease isolation, and rate limiting.
- **`run_tests` sandbox isolation:** ensuring test commands cannot mutate `repo_root` or escape their ephemeral sandbox via symlinks or build-output directories.
- **Adapter process & parser safety:** untrusted repository imports, JSON-RPC framing, zstd decompression bombs, and path-traversal guards in `sace-git` and language adapters.

Never commit tokens, private keys, certificates, or personal details into source code, tests, fixtures, or logs.
