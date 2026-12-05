//! `sace-server` CLI binary (`serve`, `token`, `repo`, `proxy`, `apply-delta`).

use crate::auth::{Role, TokenStore};
use crate::promote;
use crate::registry::{AddAdaptersRequest, RegistryConfig, RepoRegistry, parse_adapter_specs};
use crate::tls::{TlsConfig, load_server_config, serve_http, serve_https};
use crate::{AppState, ServerConfig, build_router, metrics};
use serde_json::json;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::watch;

/// Entry point for the `sace-server` CLI (`serve`, `token`, `repo`, `proxy`, `apply-delta`,
/// `git`, `doctor`, `upgrade`), shared by both `sace-server` and `sace server`.
pub fn run_server_cli() -> ExitCode {
    // The in-process Rust adapter's direct-`rustc` engine runs THIS executable as Cargo's
    // `RUSTC_WRAPPER` for flag capture: answer that before any argument parsing or runtime.
    if let Some(code) = sace_adapter_rs::rustc_wrapper_entry() {
        std::process::exit(code);
    }
    serve_main()
}

fn serve_main() -> ExitCode {
    crate::tls::install_crypto_provider();
    // Cap Tokio's blocking pool (default is 512 idle threads with multi-MB stacks, issue #301).
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .max_blocking_threads(32)
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("sace-server: failed to build Tokio runtime: {e}");
            return ExitCode::FAILURE;
        }
    };
    runtime.block_on(async {
        let raw: Vec<String> = std::env::args().skip(1).collect();
        let raw = if raw.first().is_some_and(|arg| arg == "server") {
            &raw[1..]
        } else {
            &raw
        };
        match run(raw).await {
            Ok(code) => code,
            Err(e) => {
                eprintln!("sace-server: error: {e}");
                ExitCode::FAILURE
            }
        }
    })
}

const USAGE: &str = "\
sace-server <command> [options]\n
Commands:
  serve        Run the multi-repo HTTPS/MCP server
                 --bind <addr:port> (127.0.0.1:8443)  --data-dir <dir> (./sace-data)
                 --cert <pem> --key <pem> [--client-ca <pem>] [--require-pq] | --insecure-http
                 [--lease-ms <ms>] [--workers <n> (cores/2 clamped to 4..=16)]
                 [--adapter-idle-secs <secs> ($SACE_ADAPTER_IDLE_SECS, default 600, 0=off)]
                   Reap unused stdio language adapters after this many seconds
                 [--two-phase-max-symbols <n> (unlimited, 0=off)]
                 [--tx-warn-threshold <n> (20, 0=off): soft advisory once a tx stages >= n items]
                 [--memory-budget-mb <MiB> (min(70% RAM, 80% cgroup memory.max))]: Compile /
                 Test admission budget, auto-throttled by memory pressure; 429 + Retry-After
                 beyond it (reads and edits are never throttled)
                 [--test-slots <n> (cores/4 clamped to 2..=4)]: concurrent Cargo run_tests per
                   repo, each in its own CARGO_TARGET_DIR (non-Cargo runs never wait on them)
                 [--scratch-root <abs dir> ($SACE_SCRATCH_ROOT; Windows: <drive>:\\.sace\\t, else temp)]:
                   where run_tests projections, target dirs and test-slot workspaces live; keep it
                   short on Windows so deep repo paths stay under the 260-char MAX_PATH
                 [--tool-profile <ignored>]: deprecated no-op (MCP protocol removed; server serves direct POST /v1/sgp).
                   per request with ?profile=. Under core|full|graph, hidden tools stay
                   callable; role checks are unchanged
                 [--group-commit-window-ms <ms> (0)] [--group-commit-max-batch <n> (16)]:
                   GroupCommitter config (RepoCommitter::group_committer); SqliteStore repos are
                   Ineligible and keep committing through the O(k) two-phase path
                 [--remote-workers <http://host:port,...> (--worker-token <tok> | $SACE_WORKER_TOKEN)
                   [--worker-generation <n> (1)] [--remote-worker-timeout-ms <ms> (300000)]]:
                   run every Phase 1 validation on stateless remote workers (fail-closed)
                 [--blob-store local|s3 (local, $SACE_BLOB_STORE)]: content-addressed store for
                   large / binary uploads, checked at startup (unreachable = startup fails)
                   local: [--blob-dir <dir> (<data-dir>/blobs, $SACE_BLOB_DIR)]
                   s3:    --s3-endpoint <url> ($SACE_S3_ENDPOINT, e.g. http://127.0.0.1:9100 for RustFS)
                          --s3-access-key <key> ($SACE_S3_ACCESS_KEY)
                          --s3-secret-key <secret> ($SACE_S3_SECRET_KEY, never logged; prefer the env)
                          [--s3-bucket <name> (sace-blobs, $SACE_S3_BUCKET)]
                          [--s3-region <region> (us-east-1, $SACE_S3_REGION)]
                          [--s3-public-endpoint <url> ($SACE_S3_PUBLIC_ENDPOINT)]
                          [--s3-prefix <prefix> ($SACE_S3_PREFIX)]
                          [--s3-create-bucket ($SACE_S3_CREATE_BUCKET=1|true)]
               serve --worker-mode --adapter <spec>... (--worker-token <tok> | $SACE_WORKER_TOKEN)
                 [--root <path>] [--bind <addr:port> (127.0.0.1:8444)] [--worker-generation <n> (1)]
                 [--cert <pem> --key <pem>]: stateless remote compiler worker
                   (POST /v1/worker/validate, GET /v1/worker/health)
  token        Mint, list, or revoke scoped Bearer tokens
                 token create --data-dir <dir> --agent <id> --role read|commit|admin --repo <id|*>...
                   [--allow-path <GLOB>]... [--deny-path <GLOB>]... [--allow-protected]
                   read: graph queries; commit (alias agent): + stage, commit, branches,
                   run_tests, PR export, REST git pull; admin: + host-path tools (pull_from_git, export_git,
                   sync_from_git, slice_pr, gc_sweep) and repo / adapter administration
                 token list   --data-dir <dir>
                 token revoke --data-dir <dir> <token_id>
  repo         Register, list, inspect, pin, or add adapters to repositories
                 repo register --data-dir <dir> --id <repo> [--root <path>]
                               [--adapter <spec>]... [--no-default-text] [--import [--agent <id>]] [--no-pin]
                               defaults to text=builtin:** for unadapted text files,
                               unless a text route is supplied or --no-default-text is set
                 repo add-adapter --data-dir <dir> --id <repo> --adapter <spec> [--adapter <spec>]...
                               [--no-promote] [--agent <id>] [--no-pin]
                               register adapter(s) on a live repo and promote matching containers
                               on `main` in place (byte-exact gate, fail-closed, one commit)
                 repo list     --data-dir <dir>
                 repo show     --data-dir <dir> --id <repo>
                               the repo's adapters with their pinned bundle hash and pin state
                 repo config check <file> [--local] [--data-dir <dir> --id <repo>]
                               validate a sace.toml draft (or, with --local, a local.toml); with
                               --id also against the repo's `main` snapshot, local values and
                               host checkout. Exits 1 when it is invalid
                 repo config show --data-dir <dir> --id <repo>
                               the repo's committed sace.toml (read from `main`), its local.toml
                               and what they report
                 repo pin      --data-dir <dir> --id <repo> [--language <lang>]...
                               (re-)pin stdio adapters from their source commands: the explicit
                               step that promotes a rebuilt adapter; a running `serve` hot-swaps
               stdio adapters are pinned into <dir>/adapters/<lang>@<hash>/ at register /
               add-adapter time and run from there (--no-pin runs the source path directly)
               <spec> = lang=builtin | lang=program[,arg...] | lang=[\"program\",\"arg\",...]
  apply-delta  Fetch and overlay a tx/snapshot delta inside a VM
                 apply-delta --url <https://.../delta> (--token <tok> | $SACE_TOKEN) --out <dir>
                             [--ca <pem>] [--max-retries <n>]
  git          Git sync status / pull against a running `serve` (Bearer auth)
                 git status --url <http(s)://host:port> --repo <id> (--token <tok> | $SACE_TOKEN)
                            [--target-ref main] [--tracking-ref origin-main] [--ca <pem>]
                            [--max-retries <n> (3)]
                 git pull   --url <http(s)://host:port> --repo <id> (--token <tok> | $SACE_TOKEN)
                            [--remote origin] [--branch main] [--tracking-ref origin-main]
                            [--target-ref main] [--from <sha>] [--no-fetch] [--ca <pem>]
                            [--max-retries <n> (0)]
                   exits 2 (conflicting symbol_ids on stderr) when the pull did not merge
  doctor       End-to-end health check of a running server, for agents to gate on
                 doctor --runtime --url <http(s)://host:port> --repo <id> (--token <tok> | $SACE_TOKEN)
                        [--ca <pem>] [--data-dir <server data dir>] [--min-role read|commit|admin (read)]
                        [--target-ref main] [--tracking-ref origin-main] [--remote origin]
                        [--test-command <program> [--test-arg <arg>]... (git --version) | --no-run-tests]
                        [--timeout-ms <ms> (30000)] [--run-tests-timeout-ms <ms> (300000)] [--json]
                   checks server, sgp (direct POST /v1/repos/<repo>/sgp), token, git, repo_root, adapters, run_tests;
                   one line per check with a fix hint (or --json); exits 1 if any check FAILs
  upgrade      Upgrade a running server in one command, rolling back on failure
                 upgrade --from <new binary> --data-dir <dir> --url <http(s)://host:port>
                         --repo <id> (--token <tok> | $SACE_TOKEN) [--ca <pem>]
                         [--binary <installed binary> (this executable)]
                         [--restart-command <program> [--restart-arg <arg>]... (the recorded serve
                          argv and environment; `sace service` servers restart through it)]
                         [--stop-command <program> [--stop-arg <arg>]...: stop through another
                          supervisor (systemd, launchd, ...); needs --restart-command]
                         [--pid <running server pid> (from <dir>/serve.json)]
                         [--stop-timeout-ms <ms> (20000)] [--start-timeout-ms <ms> (60000)]
                         [--min-role read|commit|admin] [--test-command <program> [--test-arg <arg>]...
                         | --no-run-tests] [--run-tests-timeout-ms <ms> (300000)]
                         [--stop-stale-proxies] [--force] [--json]
                   stop -> back up DBs -> swap binary (rename, then copy) -> restart -> smoke test
                   (doctor checks) -> report stale proxies; restores the old binary and data if the
                   new server fails to start or the smoke test fails; exits 1 unless upgraded";

/// Token store file inside `--data-dir`, shared by `serve` and `token ...`.
const TOKENS_FILE: &str = "tokens.json";

/// Token mutations are persisted to disk; a running `serve` live-reloads `tokens.json`.
const RESTART_NOTE: &str = "sace-server: note: a running `serve` picks up token changes (incl. \
     revocations) within a few seconds, or at once via `POST /v1/admin/reload`";

/// How often `serve` reaps expired transaction leases (durable rows AND MCP engine txs).
const REAP_INTERVAL: Duration = Duration::from_secs(5);

/// How often `serve` checks `tokens.json` / `registry.json` for out-of-process edits.
const RELOAD_INTERVAL: Duration = Duration::from_secs(2);

/// A user-facing CLI failure (printed as `sace-server: error: ...`, exit code 1).
#[derive(Debug)]
struct CliError(String);

impl std::fmt::Display for CliError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

fn err<T>(msg: impl Into<String>) -> Result<T, CliError> {
    Err(CliError(msg.into()))
}

// `CliError` deliberately does not implement `Error`, so this blanket impl is coherent.
impl<E: std::error::Error> From<E> for CliError {
    fn from(e: E) -> Self {
        Self(e.to_string())
    }
}

/// Parsed `--flag value` / `--flag=value` options (repeatable) plus positional arguments.
#[derive(Debug, Default)]
struct Args {
    opts: BTreeMap<String, Vec<String>>,
    flags: Vec<String>,
    positional: Vec<String>,
}

impl Args {
    /// Parse `raw`; `bool_flags` lists the options that take no value.
    fn parse(raw: &[String], bool_flags: &[&str], value_opts: &[&str]) -> Result<Self, CliError> {
        let mut args = Self::default();
        let mut iter = raw.iter();
        while let Some(arg) = iter.next() {
            let Some(name) = arg.strip_prefix("--") else {
                args.positional.push(arg.clone());
                continue;
            };
            let (name, inline) = match name.split_once('=') {
                Some((n, v)) => (n, Some(v.to_string())),
                None => (name, None),
            };
            if bool_flags.contains(&name) {
                if inline.is_some() {
                    return err(format!("--{name} takes no value"));
                }
                args.flags.push(name.to_string());
            } else if value_opts.contains(&name) {
                let value = match inline {
                    Some(v) => v,
                    None => iter
                        .next()
                        .cloned()
                        .ok_or_else(|| CliError(format!("--{name} requires a value")))?,
                };
                args.opts.entry(name.to_string()).or_default().push(value);
            } else {
                return err(format!("unknown option --{name}"));
            }
        }
        Ok(args)
    }

    fn opt(&self, name: &str) -> Option<&str> {
        self.opts
            .get(name)
            .and_then(|v| v.last())
            .map(String::as_str)
    }

    fn required(&self, name: &str) -> Result<&str, CliError> {
        self.opt(name)
            .ok_or_else(|| CliError(format!("missing required --{name}")))
    }

    fn all(&self, name: &str) -> Vec<String> {
        self.opts.get(name).cloned().unwrap_or_default()
    }

    fn flag(&self, name: &str) -> bool {
        self.flags.iter().any(|f| f == name)
    }

    fn data_dir(&self) -> PathBuf {
        PathBuf::from(self.opt("data-dir").unwrap_or("./sace-data"))
    }

    fn parsed<T: std::str::FromStr>(&self, name: &str, default: T) -> Result<T, CliError> {
        self.opt(name).map_or(Ok(default), |raw| {
            raw.parse()
                .map_err(|_| CliError(format!("invalid --{name} `{raw}`")))
        })
    }

    fn no_positional(&self, cmd: &str) -> Result<(), CliError> {
        match self.positional.first() {
            Some(extra) => err(format!("unexpected argument `{extra}` for `{cmd}`")),
            None => Ok(()),
        }
    }
}

fn print_json(value: &serde_json::Value) -> Result<(), CliError> {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}

async fn shutdown_signal() {
    let ctrl_c = async {
        if tokio::signal::ctrl_c().await.is_err() {
            std::future::pending::<()>().await;
        }
    };
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut sigterm) => {
                sigterm.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        () = ctrl_c => {}
        () = terminate => {}
        () = crate::service::wait_for_shutdown() => {},
        () = managed_shutdown() => {}
    }
    eprintln!("sace-server: shutdown signal received, draining connections");
}

fn tls_from_args(args: &Args) -> Result<Option<TlsConfig>, CliError> {
    let cert = args.opt("cert");
    let key = args.opt("key");
    let client_ca = args.opt("client-ca").map(PathBuf::from);
    let require_pq = args.flag("require-pq");
    if args.flag("insecure-http") {
        if cert.is_some() || key.is_some() || client_ca.is_some() || require_pq {
            return err("--insecure-http conflicts with --cert/--key/--client-ca/--require-pq");
        }
        return Ok(None);
    }
    match (cert, key) {
        (Some(cert), Some(key)) => Ok(Some(TlsConfig {
            cert_pem: PathBuf::from(cert),
            key_pem: PathBuf::from(key),
            client_ca_pem: client_ca,
            require_pq,
        })),
        _ => err(
            "serve requires --cert and --key (TLS), or --insecure-http for plain HTTP behind a \
             TLS-terminating proxy / local dev",
        ),
    }
}

/// `serve`'s [`ServerConfig`]: every flag overrides [`ServerConfig::default`] verbatim. Without
/// `--workers`, the per-repo compiler pool is sized for this host by
/// [`crate::default_compiler_workers`], and Cargo `run_tests` slots by
/// [`crate::default_test_slots`].
fn serve_config(args: &Args) -> Result<ServerConfig, CliError> {
    let defaults = ServerConfig::default();
    let lease_ms: u64 = args.parsed("lease-ms", defaults.default_lease_ms)?;
    let workers: usize = args.parsed("workers", defaults.compiler_workers_per_repo)?;
    let test_slots: usize = args.parsed("test-slots", defaults.test_slots_per_repo)?;
    let adapter_idle_secs = if args.opt("adapter-idle-secs").is_some() {
        args.parsed("adapter-idle-secs", defaults.adapter_idle_secs)?
    } else {
        match std::env::var("SACE_ADAPTER_IDLE_SECS") {
            Ok(raw) => raw.parse().map_err(|_| {
                CliError("SACE_ADAPTER_IDLE_SECS must be a non-negative integer".to_owned())
            })?,
            Err(std::env::VarError::NotPresent) => defaults.adapter_idle_secs,
            Err(error) => return err(format!("cannot read SACE_ADAPTER_IDLE_SECS: {error}")),
        }
    };
    let memory_budget_mb = match args.opt("memory-budget-mb") {
        None => None,
        Some(raw) => match raw.trim().parse::<u64>() {
            Ok(mb) if mb > 0 => Some(mb),
            _ => {
                return err(format!(
                    "--memory-budget-mb must be a positive number of MiB, got `{raw}`"
                ));
            }
        },
    };
    let group_commit_max_batch: usize =
        args.parsed("group-commit-max-batch", defaults.group_commit_max_batch)?;
    if lease_ms == 0 || workers == 0 || test_slots == 0 || group_commit_max_batch == 0 {
        return err(
            "--lease-ms, --workers, --test-slots and --group-commit-max-batch must be greater than zero",
        );
    }
    if let Some(profile) = args.opt("tool-profile") {
        eprintln!(
            "sace-server: warning: --tool-profile {profile} is deprecated and ignored (MCP protocol removed; server serves direct POST /v1/sgp only)"
        );
    } else if std::env::var("SACE_TOOL_PROFILE").is_ok_and(|v| !v.trim().is_empty()) {
        eprintln!(
            "sace-server: warning: SACE_TOOL_PROFILE is deprecated and ignored (MCP protocol removed; server serves direct POST /v1/sgp only)"
        );
    }
    let remote_urls: Vec<String> = args
        .all("remote-workers")
        .iter()
        .flat_map(|v| v.split(','))
        .map(str::trim)
        .filter(|u| !u.is_empty())
        .map(str::to_string)
        .collect();
    let remote_workers = if remote_urls.is_empty() {
        None
    } else {
        let timeout_ms: u64 = args.parsed(
            "remote-worker-timeout-ms",
            crate::remote_worker::DEFAULT_REMOTE_WORKER_TIMEOUT_MS,
        )?;
        Some(Arc::new(crate::remote_worker::RemoteWorkerPool::new(
            &remote_urls,
            worker_token_arg(args)?,
            args.parsed("worker-generation", 1u64)?,
            Duration::from_millis(timeout_ms),
        )?))
    };
    let data_dir = args.data_dir();
    let blob_store = blob_store_config(args, &data_dir, &|var| std::env::var(var).ok())?;
    Ok(ServerConfig {
        bind_addr: args.opt("bind").unwrap_or(&defaults.bind_addr).to_string(),
        data_dir,
        default_lease_ms: lease_ms,
        compiler_workers_per_repo: workers,
        adapter_idle_secs,
        two_phase_max_symbols: args
            .parsed("two-phase-max-symbols", defaults.two_phase_max_symbols)?,
        tx_warn_threshold: args.parsed("tx-warn-threshold", defaults.tx_warn_threshold)?,
        test_slots_per_repo: test_slots,
        memory_budget_mb,
        group_commit_window_ms: args
            .parsed("group-commit-window-ms", defaults.group_commit_window_ms)?,
        group_commit_max_batch,
        remote_workers,
        blob_store: Some(blob_store),
        ..defaults
    })
}

/// The remote-worker bearer token: `--worker-token`, else `$SACE_WORKER_TOKEN` (non-empty).
fn worker_token_arg(args: &Args) -> Result<String, CliError> {
    let token = args
        .opt("worker-token")
        .map(str::to_string)
        .or_else(|| std::env::var("SACE_WORKER_TOKEN").ok())
        .unwrap_or_default();
    if token.is_empty() {
        return err(
            "--remote-workers / --worker-mode need --worker-token <tok> (or $SACE_WORKER_TOKEN)",
        );
    }
    Ok(token)
}

/// Actionable startup error for a blob store that cannot be built or is not ready.
fn blob_store_not_ready(
    config: &crate::blob_store::BlobStoreConfig,
    error: &crate::blob_store::BlobError,
) -> CliError {
    use crate::blob_store::BlobStoreConfig;
    let hint = match config {
        BlobStoreConfig::Local { .. } => {
            "check that the directory is writable or pass --blob-dir <dir>"
        }
        BlobStoreConfig::S3(_) => {
            "check that the endpoint is reachable (is RustFS / MinIO running?), the access / secret \
             key are valid and the bucket exists (or pass --s3-create-bucket)"
        }
    };
    CliError(format!(
        "blob store {} is not ready: {error}; {hint}",
        describe_blob_store(config)
    ))
}

/// One-line, credential-free description of a blob store for startup logs and errors.
fn describe_blob_store(config: &crate::blob_store::BlobStoreConfig) -> String {
    use crate::blob_store::BlobStoreConfig;
    match config {
        BlobStoreConfig::Local { root } => format!("local (dir {})", root.display()),
        BlobStoreConfig::S3(s3) => {
            let prefix = if s3.prefix.is_empty() {
                String::new()
            } else {
                format!(", prefix {}", s3.prefix)
            };
            format!(
                "s3 (endpoint {}, bucket {}, region {}{prefix}{})",
                s3.endpoint,
                s3.bucket,
                s3.region,
                if s3.create_bucket {
                    ", create-bucket"
                } else {
                    ""
                },
            )
        }
    }
}

/// `serve`'s blob store (#177): each `--blob-store` / `--blob-dir` / `--s3-*` flag wins over its
/// `$SACE_*` variable, which wins over the default. `env` is injected so tests never touch the
/// process environment. `--blob-store s3` without an endpoint, access key or secret key is
/// refused; the error names the missing flags, never a secret value.
fn blob_store_config(
    args: &Args,
    data_dir: &Path,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<crate::blob_store::BlobStoreConfig, CliError> {
    use crate::blob_store::{BlobStoreConfig, S3Config};
    let value = |flag: &str, var: &str| -> Option<String> {
        let given = args.opt(flag).map(str::to_string).or_else(|| env(var))?;
        let trimmed = given.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_string())
    };
    let kind = value("blob-store", "SACE_BLOB_STORE").unwrap_or_else(|| "local".to_string());
    match kind.to_ascii_lowercase().as_str() {
        "local" => Ok(BlobStoreConfig::Local {
            root: value("blob-dir", "SACE_BLOB_DIR")
                .map_or_else(|| data_dir.join("blobs"), PathBuf::from),
        }),
        "s3" => {
            let endpoint = value("s3-endpoint", "SACE_S3_ENDPOINT");
            let access_key = value("s3-access-key", "SACE_S3_ACCESS_KEY");
            let secret_key = value("s3-secret-key", "SACE_S3_SECRET_KEY");
            let missing: Vec<&str> = [
                (
                    endpoint.is_none(),
                    "--s3-endpoint <url> ($SACE_S3_ENDPOINT)",
                ),
                (
                    access_key.is_none(),
                    "--s3-access-key <key> ($SACE_S3_ACCESS_KEY)",
                ),
                (
                    secret_key.is_none(),
                    "--s3-secret-key <secret> ($SACE_S3_SECRET_KEY)",
                ),
            ]
            .into_iter()
            .filter_map(|(absent, hint)| absent.then_some(hint))
            .collect();
            let (Some(endpoint), Some(access_key), Some(secret_key)) =
                (endpoint, access_key, secret_key)
            else {
                return err(format!("--blob-store s3 needs {}", missing.join(", ")));
            };
            let env_create = match env("SACE_S3_CREATE_BUCKET") {
                None => false,
                Some(raw) => match raw.trim().to_ascii_lowercase().as_str() {
                    "" | "0" | "false" | "no" | "off" => false,
                    "1" | "true" | "yes" | "on" => true,
                    _ => {
                        return err(format!(
                            "$SACE_S3_CREATE_BUCKET must be 1|true or 0|false, got `{raw}`"
                        ));
                    }
                },
            };
            Ok(BlobStoreConfig::S3(S3Config {
                endpoint,
                public_endpoint: value("s3-public-endpoint", "SACE_S3_PUBLIC_ENDPOINT"),
                bucket: value("s3-bucket", "SACE_S3_BUCKET")
                    .unwrap_or_else(|| "sace-blobs".to_string()),
                region: value("s3-region", "SACE_S3_REGION")
                    .unwrap_or_else(|| "us-east-1".to_string()),
                access_key,
                secret_key,
                create_bucket: args.flag("s3-create-bucket") || env_create,
                prefix: value("s3-prefix", "SACE_S3_PREFIX").unwrap_or_default(),
            }))
        }
        other => err(format!(
            "--blob-store / $SACE_BLOB_STORE must be `local` or `s3`, got `{other}`"
        )),
    }
}

/// `serve`'s value options for the content-addressed blob store (#177); `--s3-create-bucket` is
/// its only boolean flag.
const BLOB_STORE_OPTS: &[&str] = &[
    "blob-store",
    "blob-dir",
    "s3-endpoint",
    "s3-public-endpoint",
    "s3-bucket",
    "s3-region",
    "s3-access-key",
    "s3-secret-key",
    "s3-prefix",
];

async fn cmd_serve(raw: &[String]) -> Result<(), CliError> {
    // Before anything slow: a launcher that exits meanwhile would reparent this process.
    let supervisor = crate::service::supervisor();
    let value_opts: Vec<&str> = [
        "bind",
        "data-dir",
        "cert",
        "key",
        "client-ca",
        "lease-ms",
        "workers",
        "adapter-idle-secs",
        "two-phase-max-symbols",
        "tx-warn-threshold",
        "test-slots",
        "scratch-root",
        "tool-profile",
        "memory-budget-mb",
        "group-commit-window-ms",
        "group-commit-max-batch",
        "remote-workers",
        "remote-worker-timeout-ms",
        "worker-token",
        "worker-generation",
        "adapter",
        "root",
    ]
    .into_iter()
    .chain(BLOB_STORE_OPTS.iter().copied())
    .collect();
    let args = Args::parse(
        raw,
        &[
            "insecure-http",
            "require-pq",
            "worker-mode",
            "s3-create-bucket",
        ],
        &value_opts,
    )?;
    args.no_positional("serve")?;
    let tls = tls_from_args(&args)?;
    if args.flag("worker-mode") {
        return cmd_worker(&args, tls.as_ref()).await;
    }
    let config = serve_config(&args)?;
    std::fs::create_dir_all(&config.data_dir)?;
    // Before any repo opens: every `run_tests` projection and target dir lives under it (#282).
    if let Some(root) = args.opt("scratch-root") {
        sace_mcp::test_runner::set_scratch_root(PathBuf::from(root)).map_err(CliError)?;
    }

    // Fail closed on bad TLS material BEFORE binding the port.
    let server_tls = tls.as_ref().map(load_server_config).transpose()?;
    let auth = TokenStore::load_from_file(config.data_dir.join(TOKENS_FILE))?;
    let registry = open_serve_registry(&config)?;
    for entry in registry.list() {
        for warning in crate::adapter_pin::unpinned_warnings(&entry) {
            eprintln!("sace-server: warning: {warning}");
        }
    }
    // Fail fast (#177): an unreachable S3 endpoint or unwritable blob dir stops startup here,
    // before the port is bound, instead of failing the first upload. Never logs the secret key.
    let blob_config = config
        .blob_store
        .clone()
        .unwrap_or_else(|| crate::blob_store::BlobStoreConfig::default_local(&config.data_dir));
    let blobs = crate::blob_store::AnyBlobStore::from_config(&blob_config)
        .map_err(|e| blob_store_not_ready(&blob_config, &e))?;
    blobs
        .ensure_ready()
        .await
        .map_err(|e| blob_store_not_ready(&blob_config, &e))?;
    eprintln!(
        "sace-server: blob store {}",
        describe_blob_store(&blob_config)
    );
    let state = AppState::new(
        config.clone(),
        Arc::new(auth),
        Arc::new(registry),
        Arc::new(metrics::ServerMetrics::new()),
    )
    // MCP sessions are stateless HMAC tokens under `{data-dir}/session.key`: they survive this
    // process. A corrupt key file fails startup instead of being regenerated.
    .with_session_key_dir(&config.data_dir)?
    .with_blob_store(Arc::new(blobs));
    let app = build_router(state.clone());

    let listener = TcpListener::bind(&config.bind_addr).await?;
    let addr = listener.local_addr()?;
    let scheme = if server_tls.is_some() {
        "https"
    } else {
        "http"
    };
    let mtls = tls.as_ref().is_some_and(|t| t.client_ca_pem.is_some());
    eprintln!(
        "sace-server: listening on {scheme}://{addr} (data-dir {}, mTLS {}, {} token(s), {} repo(s))",
        config.data_dir.display(),
        if mtls { "on" } else { "off" },
        state.auth.token_count(),
        state.registry.list().len(),
    );

    let scheduler = Arc::clone(&state.registry.config().scheduler);
    eprintln!(
        "sace-server: memory budget {} MiB for Compile / Test admission ({} compile slot(s)), \
         auto-throttled by memory pressure every {} ms",
        scheduler.static_budget_mb(),
        scheduler.compile_slots(),
        crate::pressure::SAMPLE_INTERVAL_MS,
    );

    // `<data-dir>/serve.json` lets `upgrade` (#140) find, stop and restart this server. It
    // stops it through the file `$SACE_MANAGED_STOP` names (what `sace down` writes), or
    // `<data-dir>/serve.stop` without one: no signals, so it works the same on Windows.
    let pid = std::process::id();
    let stop_file = crate::upgrade::serve_stop_file(&config.data_dir);
    record_serve_state(
        &config.data_dir,
        pid,
        &addr.to_string(),
        &stop_file,
        supervisor,
    );
    let (stop_reaper, reaper_stopped) = watch::channel(false);
    let pressure_loop = tokio::spawn(crate::pressure::run_pressure_loop(
        scheduler,
        crate::pressure::SystemPressureSampler::default(),
        reaper_stopped.clone(),
    ));
    let auto_sync = tokio::spawn(crate::auto_sync::run(state.clone(), reaper_stopped.clone()));
    let temp_root = std::env::temp_dir();
    // The repos' `gc_sweep` opt-in and test-target gate are registry instance state
    // (`open_serve_registry`); shutdown cleanup closes that same gate. `run_tests` writes under
    // the (possibly short, #282) scratch root, sace-git and older processes under the temp dir:
    // both are swept.
    let scratch = crate::scratch_maintenance::ScratchMaintenance::from_env(temp_root)
        .with_extra_root(sace_mcp::test_runner::scratch_base_dir())
        .with_test_targets(Arc::clone(&state.registry.config().test_targets));
    let (stop_scratch, scratch_stopped) = watch::channel(false);
    let scratch_clock = Arc::clone(state.registry.clock());
    let scratch_task = tokio::spawn(scratch.clone().run(scratch_stopped, scratch_clock));
    let tls_app = app.clone();
    let tls_stop = reaper_stopped.clone();
    let sharing = tokio::spawn(async move {
        if let Err(error) = crate::cli::serve_shared(tls_app, tls_stop).await {
            eprintln!("sace-server: shared TLS listener failed: {error}");
        }
    });
    let reaper = tokio::spawn(reap_leases(state, reaper_stopped));
    let shutdown = async {
        shutdown_or_stop_file(stop_file).await;
        stop_scratch.send_replace(true);
    };
    let result = match server_tls {
        Some(server_tls) => serve_https(listener, server_tls, app, shutdown).await,
        None => serve_http(listener, app, shutdown).await,
    };
    stop_scratch.send_replace(true);
    stop_reaper.send_replace(true);
    // A panicked reaper must not mask the server result; it has nothing left to flush.
    let _reaper_done = reaper.await;
    let _pressure_done = pressure_loop.await;
    let _sync_done = auto_sync.await;
    let _sharing_done = sharing.await;
    if let Err(error) = scratch_task.await {
        eprintln!("sace-server: scratch maintenance task failed: {error}");
    }
    scratch.cleanup_on_exit().await;
    crate::upgrade::clear_serve_state(&config.data_dir, pid);
    result?;
    eprintln!("sace-server: stopped cleanly");
    Ok(())
}

/// Write `<data-dir>/serve.json` for `upgrade`. A failure only disables upgrades of this
/// process, so it is reported and serving continues.
fn record_serve_state(
    data_dir: &Path,
    pid: u32,
    bind: &str,
    stop_file: &Path,
    supervisor: Option<String>,
) {
    let exe = std::env::current_exe().unwrap_or_default();
    let state = crate::upgrade::ServeState {
        pid,
        exe_sha256: crate::upgrade::file_sha256(&exe).unwrap_or_default(),
        exe,
        args: std::env::args().skip(1).collect(),
        cwd: std::env::current_dir().unwrap_or_default(),
        bind: bind.to_string(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        stop_file: Some(stop_file.to_path_buf()),
        supervisor,
        env: crate::upgrade::current_env(),
    };
    if let Err(e) = crate::upgrade::write_serve_state(data_dir, &state) {
        eprintln!(
            "sace-server: warning: cannot write serve.json ({e}); `upgrade` cannot restart this server"
        );
    }
}

/// Resolves on SIGINT / SIGTERM, a service stop, or once `stop_file` (see
/// [`crate::upgrade::serve_stop_file`]) exists.
async fn shutdown_or_stop_file(stop_file: PathBuf) {
    tokio::select! {
        () = shutdown_signal() => {}
        () = crate::upgrade::wait_for_stop_file(&stop_file) => {
            eprintln!("sace-server: {} requested a shutdown, draining connections", stop_file.display());
        }
    }
}

/// `serve --worker-mode`: a STATELESS remote compiler worker (no repos, no store, no txs) that
/// serves only `POST /v1/worker/validate` + `GET /v1/worker/health` with one warm, probed adapter
/// router, bearer-authenticated by `--worker-token` / `$SACE_WORKER_TOKEN`.
async fn cmd_worker(args: &Args, tls: Option<&TlsConfig>) -> Result<(), CliError> {
    let specs = parse_adapter_specs(&args.all("adapter"))?;
    if specs.is_empty() {
        return err("--worker-mode needs at least one --adapter <spec>");
    }
    let token = worker_token_arg(args)?;
    let generation: u64 = args.parsed("worker-generation", 1)?;
    let server_tls = tls.map(load_server_config).transpose()?;
    let root = args.opt("root").map(PathBuf::from);
    let adapter = crate::remote_worker::spawn_worker_adapter(&specs, root.as_deref())?;
    let app = crate::remote_worker::routes(crate::remote_worker::WorkerState::new(
        adapter, &token, generation,
    ));
    let listener = TcpListener::bind(args.opt("bind").unwrap_or("127.0.0.1:8444")).await?;
    let addr = listener.local_addr()?;
    let scheme = if server_tls.is_some() {
        "https"
    } else {
        "http"
    };
    eprintln!("sace-server: remote compiler worker on {scheme}://{addr} (generation {generation})");
    match server_tls {
        Some(server_tls) => serve_https(listener, server_tls, app, shutdown_signal()).await?,
        None => serve_http(listener, app, shutdown_signal()).await?,
    }
    eprintln!("sace-server: worker stopped cleanly");
    Ok(())
}

/// Background maintenance until `stop` flips to `true`: reap expired leases every
/// [`REAP_INTERVAL`] and live-reload admin files every [`RELOAD_INTERVAL`].
async fn reap_leases(state: AppState, mut stop: watch::Receiver<bool>) {
    let mut reap = tokio::time::interval(REAP_INTERVAL);
    reap.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut reload = tokio::time::interval(RELOAD_INTERVAL);
    reload.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _tick = reap.tick() => reap_open_repos(&state).await,
            _tick = reload.tick() => reload_admin_files(&state).await,
            _changed = stop.changed() => break,
        }
    }
}

/// One live-reload check of `tokens.json` + `registry.json` (file I/O on the blocking pool).
async fn reload_admin_files(state: &AppState) {
    let state = state.clone();
    match tokio::task::spawn_blocking(move || state.reload_changed_admin_files()).await {
        Ok(Ok(())) => {}
        // Logged once per bad file version (fingerprints are remembered); live state is kept.
        Ok(Err(e)) => eprintln!("sace-server: live reload rejected, keeping current state: {e}"),
        Err(e) => eprintln!("sace-server: live reload task failed: {e}"),
    }
}

/// Load the persisted multi-repo registry (`{data_dir}/registry.json`), creating `data_dir`.
fn open_registry(data_dir: &Path) -> Result<RepoRegistry, CliError> {
    RepoRegistry::open_at(data_dir).map_err(CliError::from)
}

fn cmd_token(raw: &[String]) -> Result<(), CliError> {
    let Some((sub, rest)) = raw.split_first() else {
        return err("usage: sace-server token <create|list|revoke> ...");
    };
    let args = if sub == "create" {
        Args::parse(
            rest,
            &["allow-protected"],
            &[
                "data-dir",
                "agent",
                "role",
                "repo",
                "allow-path",
                "deny-path",
            ],
        )?
    } else {
        Args::parse(rest, &[], &["data-dir", "agent", "role", "repo"])?
    };
    let data_dir = args.data_dir();
    let path = data_dir.join(TOKENS_FILE);
    match sub.as_str() {
        "create" => {
            args.no_positional("token create")?;
            let agent = args.required("agent")?;
            let role: Role = args.required("role")?.parse()?;
            let repos: Vec<String> = args
                .all("repo")
                .iter()
                .flat_map(|r| r.split(','))
                .map(str::trim)
                .filter(|r| !r.is_empty())
                .map(str::to_string)
                .collect();
            if repos.is_empty() {
                return err("missing required --repo <id|*> (repeatable or comma-separated)");
            }
            std::fs::create_dir_all(&data_dir)?;
            let store = TokenStore::load_from_file(&path)?;
            let minted = store.mint_scoped_token(
                agent,
                role,
                repos,
                args.all("allow-path"),
                args.all("deny-path"),
                args.flag("allow-protected"),
            )?;
            store.save_to_file(&path)?;
            eprintln!("{RESTART_NOTE}");
            eprintln!(
                "sace-server: token minted; the raw token is shown ONCE and is not recoverable"
            );
            print_json(&json!({
                "token_id": minted.token_id,
                "token": minted.token,
                "agent_id": minted.claims.agent_id,
                "role": minted.claims.role,
                "repos": minted.claims.repos,
                "allow_paths": minted.claims.allow_paths,
                "deny_paths": minted.claims.deny_paths,
                "allow_protected": minted.claims.can_access_protected(),
            }))
        }
        "list" => {
            args.no_positional("token list")?;
            let store = TokenStore::load_from_file(&path)?;
            let rows: Vec<_> = store
                .list_tokens()
                .into_iter()
                .map(|t| {
                    json!({
                        "token_id": t.token_id,
                        "agent_id": t.agent_id,
                        "role": t.role,
                        "repos": t.repos,
                        "allow_paths": t.allow_paths,
                        "deny_paths": t.deny_paths,
                        "allow_protected": t.allow_protected || t.role == Role::Admin,
                        "revoked": t.revoked,
                    })
                })
                .collect();
            print_json(&json!(rows))
        }
        "revoke" => {
            let [token_id] = args.positional.as_slice() else {
                return err("usage: sace-server token revoke --data-dir <dir> <token_id>");
            };
            let store = TokenStore::load_from_file(&path)?;
            let was_live = store.revoke_token(token_id)?;
            store.save_to_file(&path)?;
            eprintln!("{RESTART_NOTE}");
            print_json(&json!({ "token_id": token_id, "revoked": true, "was_live": was_live }))
        }
        other => err(format!(
            "unknown token subcommand `{other}` (expected create, list, revoke)"
        )),
    }
}

fn cmd_repo(raw: &[String]) -> Result<(), CliError> {
    let Some((sub, rest)) = raw.split_first() else {
        return err("usage: sace-server repo <register|list> ...");
    };
    let args = Args::parse(
        rest,
        &[
            "import",
            "promote",
            "no-promote",
            "no-pin",
            "no-default-text",
        ],
        &["data-dir", "id", "root", "adapter", "agent", "language"],
    )?;
    args.no_positional("repo")?;
    if args.flag("no-pin") && !matches!(sub.as_str(), "register" | "add-adapter") {
        return err("--no-pin only applies to `repo register` and `repo add-adapter`");
    }
    if args.opt("language").is_some() && sub != "pin" {
        return err("--language only applies to `repo pin`");
    }
    if args.flag("no-default-text") && sub != "register" {
        return err("--no-default-text only applies to `repo register`");
    }
    match sub.as_str() {
        "add-adapter" => cmd_repo_add_adapter(&args),
        "show" => cmd_repo_show(&args),
        "pin" => cmd_repo_pin(&args),
        "register" => {
            if args.flag("promote") || args.flag("no-promote") {
                return err("--promote / --no-promote only apply to `repo add-adapter`");
            }
            let registry = cli_registry(&args, !args.flag("no-pin"), None)?;
            let id = args.required("id")?;
            let root = args
                .opt("root")
                .map(|r| {
                    sace_host::canonical_plain(Path::new(r))
                        .map_err(|e| CliError(format!("--root `{r}`: {e}")))
                })
                .transpose()?;
            // Same parser as `POST /v1/repos` `adapters`: the two can never drift.
            let adapters = crate::registry::registration_adapters(
                parse_adapter_specs(&args.all("adapter"))?,
                &registry.config().default_adapters,
                !args.flag("no-default-text"),
            );
            let (entry, commit_id) = if args.flag("import") {
                let Some(root) = root else {
                    return err("repo register --import requires --root <path>");
                };
                let agent = args.opt("agent").unwrap_or("sace-server");
                let outcome = registry.import_repo_with_adapters(id, &root, agent, adapters)?;
                (outcome.entry, Some(outcome.commit_id))
            } else {
                let entry = registry.new_entry(id, root, adapters)?;
                registry.register_repo(entry.clone())?;
                (entry, None)
            };
            eprintln!("{RESTART_NOTE_REPOS}");
            print_json(&json!({
                "repo_id": entry.repo_id,
                "db_path": entry.db_path,
                "repo_root": entry.repo_root,
                "adapters": entry.adapters,
                "pins": entry.pins,
                "imported_commit_id": commit_id,
                "registry": registry.registry_path(),
            }))
        }
        "list" => {
            let registry = open_registry(&args.data_dir())?;
            let rows: Vec<_> = registry
                .list()
                .into_iter()
                .map(|r| {
                    json!({
                        "repo_id": r.repo_id,
                        "db_path": r.db_path,
                        "repo_root": r.repo_root,
                    })
                })
                .collect();
            print_json(&json!(rows))
        }
        other => err(format!(
            "unknown repo subcommand `{other}` (expected register, add-adapter, list, show, pin)"
        )),
    }
}

/// `repo config check|show` (#142): validate a `sace.toml` / `local.toml` draft, or show what a
/// registered repo's `main` snapshot and local state hold. Nothing is written.
fn cmd_repo_config(raw: &[String]) -> Result<ExitCode, CliError> {
    use crate::repo_layout::{ConfigReport, read_local_text, snapshot_config_text};
    let Some((sub, rest)) = raw.split_first() else {
        return err("usage: sace-server repo config <check|show> ...");
    };
    let args = Args::parse(rest, &["local"], &["data-dir", "id"])?;
    // The repo's snapshot, local state and registered adapters, when `--id` names one.
    let repo = match args.opt("id") {
        None => None,
        Some(id) => {
            let registry = open_registry(&args.data_dir())?;
            let Some(entry) = registry.get_entry(id) else {
                return err(format!("repo `{id}` is not registered"));
            };
            let store = sace_store_sqlite::SqliteStore::open(&entry.db_path, 64)
                .map_err(|e| CliError(format!("cannot open `{}`: {e}", entry.db_path.display())))?;
            let (text, paths) = snapshot_config_text(&store, "main").map_err(CliError)?;
            let local = read_local_text(&args.data_dir(), id).map_err(CliError)?;
            Some((entry, text, paths, local))
        }
    };
    let report = match sub.as_str() {
        "check" => {
            let [file] = args.positional.as_slice() else {
                return err(
                    "usage: sace-server repo config check <file> [--local] [--data-dir <dir> --id <repo>]",
                );
            };
            let draft = std::fs::read_to_string(file)
                .map_err(|e| CliError(format!("cannot read `{file}`: {e}")))?;
            match (&repo, args.flag("local")) {
                (None, false) => ConfigReport::build(Some(&draft), None, None, &[], None),
                (None, true) => ConfigReport::build(None, None, Some(&draft), &[], None),
                (Some((entry, _, paths, local)), false) => ConfigReport::build(
                    Some(&draft),
                    Some(paths),
                    local.as_deref(),
                    &entry.adapters,
                    entry.repo_root.as_deref(),
                ),
                (Some((entry, text, paths, _)), true) => ConfigReport::build(
                    text.as_deref(),
                    Some(paths),
                    Some(&draft),
                    &entry.adapters,
                    entry.repo_root.as_deref(),
                ),
            }
        }
        "show" => {
            args.no_positional("repo config show")?;
            let Some((entry, text, paths, local)) = &repo else {
                return err("repo config show needs --data-dir <dir> --id <repo>");
            };
            ConfigReport::build(
                text.as_deref(),
                Some(paths),
                local.as_deref(),
                &entry.adapters,
                entry.repo_root.as_deref(),
            )
        }
        other => {
            return err(format!(
                "unknown repo config subcommand `{other}` (expected check, show)"
            ));
        }
    };
    print_json(&serde_json::to_value(&report)?)?;
    Ok(if report.ok() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

/// A CLI registry over `--data-dir`: `pin` turns on adapter pinning (#139), `max_workers` caps
/// the compiler routers a one-shot command spawns.
fn cli_registry(
    args: &Args,
    pin: bool,
    max_workers: Option<usize>,
) -> Result<RepoRegistry, CliError> {
    let mut config = RegistryConfig::new(args.data_dir());
    config.pin_adapters = pin;
    if let Some(workers) = max_workers {
        config.compiler.max_workers = workers;
    }
    Ok(RepoRegistry::open(config, Arc::new(sace_mcp::SystemClock))?)
}

/// `repo show`: one repo's entry with the pin state of every adapter (hashes the pinned bundles
/// and their sources, so it runs on demand rather than per request).
fn cmd_repo_show(args: &Args) -> Result<(), CliError> {
    let registry = open_registry(&args.data_dir())?;
    let id = args.required("id")?;
    let Some(entry) = registry.get_entry(id) else {
        return err(format!("repo `{id}` is not registered"));
    };
    print_json(&json!({
        "repo_id": entry.repo_id,
        "db_path": entry.db_path,
        "repo_root": entry.repo_root,
        "adapters": crate::adapter_pin::entry_pin_reports(&entry),
        "registry": registry.registry_path(),
    }))
}

/// `repo pin`: [`RepoRegistry::repin_adapters`], the explicit promotion of rebuilt adapters.
fn cmd_repo_pin(args: &Args) -> Result<(), CliError> {
    let registry = open_registry(&args.data_dir())?;
    let id = args.required("id")?;
    let outcomes = registry.repin_adapters(id, &args.all("language"))?;
    if outcomes.iter().any(|o| o.changed) {
        eprintln!("{RESTART_NOTE_ADAPTERS}");
    } else {
        eprintln!("sace-server: every selected adapter already runs its current source build");
    }
    print_json(&json!({
        "repo_id": id,
        "adapters": outcomes,
        "registry": registry.registry_path(),
    }))
}

/// `repo add-adapter`: the same spec parser and promotion engine as
/// `POST /v1/repos/{repo}/adapters` ([`RepoRegistry::add_adapters`]), run against the data dir
/// directly. A running `serve` hot-swaps the repo's adapters when it sees `registry.json`
/// change (within seconds, or at once via `POST /v1/admin/reload`).
fn cmd_repo_add_adapter(args: &Args) -> Result<(), CliError> {
    if args.flag("import") || args.opt("root").is_some() {
        return err("--import / --root only apply to `repo register`");
    }
    if args.flag("promote") && args.flag("no-promote") {
        return err("--promote conflicts with --no-promote");
    }
    let id = args.required("id")?;
    let adapters = promote::parse_adapter_specs(&args.all("adapter"))?;
    // One-shot CLI: one worker router is enough to validate and hand over.
    let registry = cli_registry(args, !args.flag("no-pin"), Some(1))?;
    let outcome = registry.add_adapters(
        id,
        AddAdaptersRequest {
            adapters,
            promote: !args.flag("no-promote"),
            agent_id: args.opt("agent").unwrap_or("sace-server").to_string(),
        },
    )?;
    eprintln!("{RESTART_NOTE_ADAPTERS}");
    print_json(&json!({
        "repo_id": outcome.repo_id,
        "adapters_added": promote::specs_json(&outcome.adapters_added),
        "adapters": promote::specs_json(&outcome.adapters),
        "promoted_containers": outcome.promoted_containers,
        "symbols_created": outcome.symbols_created,
        "commit_id": outcome.commit_id,
        "registry": registry.registry_path(),
    }))
}

/// `repo add-adapter` persisted a new adapter set; a running `serve` hot-swaps it.
const RESTART_NOTE_ADAPTERS: &str = "sace-server: note: a running `serve` hot-swaps the repo's \
     adapters within a few seconds (or at once via `POST /v1/admin/reload`); no restart needed";

async fn cmd_apply_delta(raw: &[String]) -> Result<(), CliError> {
    let args = Args::parse(raw, &[], &["url", "token", "out", "ca", "max-retries"])?;
    args.no_positional("apply-delta")?;
    let cfg = crate::http_client::HttpClientConfig {
        endpoint_url: args.required("url")?.to_string(),
        bearer_token: bearer_token_arg(&args)?,
        ca_pem: args.opt("ca").map(PathBuf::from),
        max_retries: args.parsed("max-retries", 3)?,
    };
    let out = PathBuf::from(args.required("out")?);
    let report = crate::http_client::fetch_and_apply_delta(&cfg, &cfg.endpoint_url, &out).await?;
    print_json(&serde_json::to_value(report)?)
}

/// Exit code of `git pull` when the server did not merge (`409` or `"merged": false`), distinct
/// from the generic failure code 1 so hooks and scripts can tell "resolve conflicts" apart.
const GIT_PULL_CONFLICT_EXIT: u8 = 2;

/// `git status|pull`: Git sync against a running `serve` (issue #58).
async fn cmd_git(raw: &[String]) -> Result<ExitCode, CliError> {
    let Some((sub, rest)) = raw.split_first() else {
        return err("missing git subcommand (expected status, pull)");
    };
    match sub.as_str() {
        "status" => {
            let (cfg, request) = git_status_args(&Args::parse(rest, &[], GIT_STATUS_OPTS)?)?;
            let report = crate::git_client::git_status(&cfg, &request).await?;
            print_json(&report)?;
            Ok(ExitCode::SUCCESS)
        }
        "pull" => {
            let (cfg, request) = git_pull_args(&Args::parse(rest, &["no-fetch"], GIT_PULL_OPTS)?)?;
            let outcome = crate::git_client::git_pull(&cfg, &request).await?;
            print_json(&outcome.body)?;
            if outcome.merged {
                return Ok(ExitCode::SUCCESS);
            }
            eprintln!(
                "sace-server: git pull did NOT merge (HTTP {}): {} conflicting symbol(s) need manual resolution",
                outcome.status,
                outcome.conflicts.len()
            );
            for symbol_id in &outcome.conflicts {
                eprintln!("  conflict: {symbol_id}");
            }
            Ok(ExitCode::from(GIT_PULL_CONFLICT_EXIT))
        }
        other => err(format!(
            "unknown git subcommand `{other}` (expected status, pull)"
        )),
    }
}

/// Value options of `git status`.
const GIT_STATUS_OPTS: &[&str] = &[
    "url",
    "repo",
    "token",
    "target-ref",
    "tracking-ref",
    "ca",
    "max-retries",
];

/// Value options of `git pull` (`--no-fetch` is its only flag).
const GIT_PULL_OPTS: &[&str] = &[
    "url",
    "repo",
    "token",
    "remote",
    "branch",
    "tracking-ref",
    "target-ref",
    "from",
    "ca",
    "max-retries",
];

/// Shared `--url` / `--repo` / token / `--ca` / `--max-retries` of `git status|pull`.
fn git_common_args(
    args: &Args,
    cmd: &str,
    default_retries: u32,
) -> Result<(crate::http_client::HttpClientConfig, String), CliError> {
    args.no_positional(cmd)?;
    let url = args.required("url")?;
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return err(format!("--url `{url}` must start with http:// or https://"));
    }
    let repo = args.required("repo")?;
    if repo.trim().is_empty() {
        return err("--repo must not be empty");
    }
    let cfg = crate::http_client::HttpClientConfig {
        endpoint_url: url.to_string(),
        bearer_token: bearer_token_arg(args)?,
        ca_pem: args.opt("ca").map(PathBuf::from),
        max_retries: args.parsed("max-retries", default_retries)?,
    };
    Ok((cfg, repo.to_string()))
}

/// A non-empty ref-like option, else `default`.
fn ref_arg(args: &Args, name: &str, default: &str) -> Result<String, CliError> {
    match args.opt(name) {
        Some(value) if value.trim().is_empty() => err(format!("--{name} must not be empty")),
        Some(value) => Ok(value.to_string()),
        None => Ok(default.to_string()),
    }
}

fn git_status_args(
    args: &Args,
) -> Result<
    (
        crate::http_client::HttpClientConfig,
        crate::git_client::GitStatusRequest,
    ),
    CliError,
> {
    use crate::git_client::{DEFAULT_TARGET_REF, GitStatusRequest};
    let (cfg, repo) = git_common_args(args, "git status", 3)?;
    let request = GitStatusRequest {
        repo,
        target_ref: ref_arg(args, "target-ref", DEFAULT_TARGET_REF)?,
        tracking_ref: given_ref_arg(args, "tracking-ref")?,
    };
    Ok((cfg, request))
}

/// `--<name>` validated like [`ref_arg`], or `None` when absent so the server applies the repo's
/// `[bridges.git]` (#142) or its built-in default.
fn given_ref_arg(args: &Args, name: &str) -> Result<Option<String>, CliError> {
    args.opt(name)
        .is_some()
        .then(|| ref_arg(args, name, ""))
        .transpose()
}

/// A pull is not idempotent once sent, so it defaults to zero retries (`--max-retries` opts in).
fn git_pull_args(
    args: &Args,
) -> Result<
    (
        crate::http_client::HttpClientConfig,
        crate::git_client::GitPullRequest,
    ),
    CliError,
> {
    use crate::git_client::{DEFAULT_TARGET_REF, GitPullRequest};
    let (cfg, repo) = git_common_args(args, "git pull", 0)?;
    let from = match args.opt("from") {
        Some(sha) if sha.trim().is_empty() => return err("--from must not be empty"),
        other => other.map(ToString::to_string),
    };
    let request = GitPullRequest {
        repo,
        remote: given_ref_arg(args, "remote")?,
        branch: given_ref_arg(args, "branch")?,
        tracking_ref: given_ref_arg(args, "tracking-ref")?,
        target_ref: ref_arg(args, "target-ref", DEFAULT_TARGET_REF)?,
        from,
        fetch: !args.flag("no-fetch"),
    };
    Ok((cfg, request))
}

/// Dispatch one CLI invocation; `Ok` carries the exit code (non-zero only for a `git pull` that
/// did not merge, see [`GIT_PULL_CONFLICT_EXIT`]).
async fn run(raw: &[String]) -> Result<ExitCode, CliError> {
    let Some((cmd, rest)) = raw.split_first() else {
        println!("{USAGE}");
        return Ok(ExitCode::SUCCESS);
    };
    match cmd.as_str() {
        "-h" | "--help" | "help" => {
            println!("{USAGE}");
            Ok(())
        }
        "serve" => cmd_serve(rest).await,
        "token" => cmd_token(rest),
        "repo" if rest.first().map(String::as_str) == Some("config") => {
            return cmd_repo_config(&rest[1..]);
        }
        "repo" => cmd_repo(rest),
        "apply-delta" => cmd_apply_delta(rest).await,
        "git" => return cmd_git(rest).await,
        "doctor" => return cmd_doctor(rest).await,
        "upgrade" => return cmd_upgrade(rest).await,
        other => err(format!(
            "unknown command `{other}` (run `sace-server --help`)"
        )),
    }
    .map(|()| ExitCode::SUCCESS)
}

/// Value options of `doctor`.
const DOCTOR_OPTS: &[&str] = &[
    "url",
    "repo",
    "token",
    "ca",
    "data-dir",
    "min-role",
    "target-ref",
    "tracking-ref",
    "remote",
    "test-command",
    "test-arg",
    "timeout-ms",
    "run-tests-timeout-ms",
];

/// Value options of `upgrade` (its own plus the doctor's for the health gate and smoke test).
const UPGRADE_OPTS: &[&str] = &[
    "from",
    "binary",
    "restart-command",
    "restart-arg",
    "stop-command",
    "stop-arg",
    "pid",
    "stop-timeout-ms",
    "start-timeout-ms",
    "url",
    "repo",
    "token",
    "ca",
    "data-dir",
    "min-role",
    "target-ref",
    "tracking-ref",
    "remote",
    "test-command",
    "test-arg",
    "timeout-ms",
    "run-tests-timeout-ms",
];

/// `upgrade --from <binary>` (issue #140); see [`crate::upgrade`].
async fn cmd_upgrade(raw: &[String]) -> Result<ExitCode, CliError> {
    let args = Args::parse(
        raw,
        &["json", "no-run-tests", "stop-stale-proxies", "force"],
        UPGRADE_OPTS,
    )?;
    let from = PathBuf::from(args.required("from")?);
    let data_dir = PathBuf::from(args.required("data-dir")?);
    let mut doctor = doctor_config_from(&args)?;
    doctor.data_dir = Some(data_dir.clone());
    let binary = match args.opt("binary") {
        Some(path) => PathBuf::from(path),
        None => std::env::current_exe()?,
    };
    let restart = match args.opt("restart-command") {
        Some(program) => {
            let mut command = vec![program.to_string()];
            command.extend(args.all("restart-arg"));
            crate::upgrade::Restart::Command(command)
        }
        None if args.opt("restart-arg").is_some() => {
            return err("--restart-arg needs --restart-command");
        }
        None => crate::upgrade::Restart::Recorded,
    };
    let stop_command = match args.opt("stop-command") {
        Some(_) if args.opt("restart-command").is_none() => {
            return err("--stop-command needs --restart-command");
        }
        Some(program) => {
            let mut command = vec![program.to_string()];
            command.extend(args.all("stop-arg"));
            Some(command)
        }
        None if args.opt("stop-arg").is_some() => {
            return err("--stop-arg needs --stop-command");
        }
        None => None,
    };
    let pid = args
        .opt("pid")
        .map(|raw| {
            raw.parse::<u32>()
                .map_err(|_| CliError(format!("invalid --pid `{raw}`")))
        })
        .transpose()?;
    let cfg = crate::upgrade::UpgradeConfig {
        from,
        binary,
        data_dir,
        doctor,
        restart,
        stop_command,
        pid,
        stop_timeout: Duration::from_millis(args.parsed("stop-timeout-ms", 20_000)?),
        start_timeout: Duration::from_millis(args.parsed("start-timeout-ms", 60_000)?),
        stop_stale_proxies: args.flag("stop-stale-proxies"),
        force: args.flag("force"),
        now_ms: crate::upgrade::wall_clock_ms,
    };
    let report = crate::upgrade::run_upgrade(cfg).await;
    if args.flag("json") {
        print_json(&report.to_json())?;
    } else {
        print!("{}", report.render_text());
    }
    Ok(if report.upgraded {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

/// `doctor --runtime` (issue #141). Setup-time detection (`doctor` without `--runtime`) is
/// #38's `sace doctor`; this binary only implements the runtime half.
async fn cmd_doctor(raw: &[String]) -> Result<ExitCode, CliError> {
    let args = Args::parse(raw, &["runtime", "json", "no-run-tests"], DOCTOR_OPTS)?;
    let cfg = doctor_config(&args)?;
    let report = crate::doctor::run_runtime_checks(&cfg).await;
    if args.flag("json") {
        print_json(&report.to_json())?;
    } else {
        print!("{}", report.render_text());
    }
    Ok(if report.ok() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

fn doctor_config(args: &Args) -> Result<crate::doctor::DoctorConfig, CliError> {
    if !args.flag("runtime") {
        return err(
            "only `doctor --runtime` is implemented (setup-time checks are `sace doctor`, #38)",
        );
    }
    doctor_config_from(args)
}

/// The doctor settings shared by `doctor --runtime` and `upgrade`.
fn doctor_config_from(args: &Args) -> Result<crate::doctor::DoctorConfig, CliError> {
    use crate::git_client::{DEFAULT_REMOTE, DEFAULT_TARGET_REF, DEFAULT_TRACKING_REF};
    if args.flag("no-run-tests") && args.opt("test-command").is_some() {
        return err("--no-run-tests conflicts with --test-command");
    }
    let (proxy, repo) = git_common_args(args, "doctor / upgrade", 0)?;
    let min_role: Role = args.opt("min-role").unwrap_or("read").parse()?;
    let test_command = if args.flag("no-run-tests") {
        None
    } else {
        let program = args.opt("test-command").unwrap_or("git");
        let mut command = vec![program.to_string()];
        match args.opt("test-command") {
            Some(_) => command.extend(args.all("test-arg")),
            None if args.opt("test-arg").is_some() => {
                return err("--test-arg needs --test-command");
            }
            None => command.push("--version".to_string()),
        }
        Some(command)
    };
    let timeout_ms: u64 = args.parsed("timeout-ms", 30_000)?;
    if timeout_ms == 0 {
        return err("--timeout-ms must be greater than zero");
    }
    let run_tests_timeout_ms: u64 = args.parsed("run-tests-timeout-ms", 300_000)?;
    if run_tests_timeout_ms == 0 {
        return err("--run-tests-timeout-ms must be greater than zero");
    }
    Ok(crate::doctor::DoctorConfig {
        url: proxy.endpoint_url,
        repo,
        token: proxy.bearer_token,
        ca_pem: proxy.ca_pem,
        data_dir: args.opt("data-dir").map(PathBuf::from),
        min_role,
        target_ref: ref_arg(args, "target-ref", DEFAULT_TARGET_REF)?,
        tracking_ref: ref_arg(args, "tracking-ref", DEFAULT_TRACKING_REF)?,
        remote: ref_arg(args, "remote", DEFAULT_REMOTE)?,
        test_command,
        step_timeout: Duration::from_millis(timeout_ms),
        run_tests_timeout: Duration::from_millis(run_tests_timeout_ms),
    })
}

/// `--token`, else `$SACE_TOKEN` (keeps the secret out of `ps` and shell history).
fn bearer_token_arg(args: &Args) -> Result<String, CliError> {
    match args.opt("token") {
        Some(token) => Ok(token.to_string()),
        None => std::env::var("SACE_TOKEN")
            .or_else(|_| err("missing required --token (or set SACE_TOKEN)")),
    }
}

/// Registry mutations are persisted to disk; a running `serve` live-reloads `registry.json`.
const RESTART_NOTE_REPOS: &str = "sace-server: note: a running `serve` serves newly registered \
     repos on their first request (or at once via `POST /v1/admin/reload`)";

/// One maintenance pass ([`crate::maintenance_tick`]): lease reaping (durable rows AND
/// MCP engine txs) over every open repo handle, plus queue / tx gauges.
async fn reap_open_repos(state: &AppState) {
    let _report = crate::maintenance_tick(state).await;
}

/// The registry `serve` hosts: `--lease-ms` / `--workers` / `--test-slots` / queue depth flow
/// into every repo.
fn open_serve_registry(config: &ServerConfig) -> Result<RepoRegistry, CliError> {
    let mut registry_config = RegistryConfig::new(&config.data_dir);
    registry_config.default_lease_ms = config.default_lease_ms;
    registry_config.compiler.max_workers = config.compiler_workers_per_repo;
    registry_config.adapter_idle_secs = config.adapter_idle_secs;
    registry_config.compiler.max_queue_depth = config.max_compile_queue;
    registry_config.two_phase_max_symbols = config.two_phase_max_symbols;
    registry_config.tx_warn_threshold = config.tx_warn_threshold;
    registry_config.test_slots_per_repo = config.test_slots_per_repo;
    // ONE lane scheduler (issue #101) shared by every repo: `--memory-budget-mb` or the
    // auto-detected budget, one exclusive `Compile` slot per compiler worker.
    let budget_mb = config
        .memory_budget_mb
        .unwrap_or_else(crate::pressure::detect_static_budget_mb);
    registry_config.scheduler = Arc::new(crate::scheduler::LaneScheduler::new(
        budget_mb,
        config.compiler_workers_per_repo,
    ));
    registry_config.group_commit_window_ms = config.group_commit_window_ms;
    registry_config.group_commit_max_batch = config.group_commit_max_batch;
    registry_config
        .remote_workers
        .clone_from(&config.remote_workers);
    // Repos registered or extended over REST pin their stdio adapters too (#139).
    registry_config.pin_adapters = true;
    // `serve` opts its repos' `gc_sweep` in to reaping dead processes' scratch dirs (#231).
    registry_config.scratch_gc = Some(sace_mcp::scratch_gc::default_scratch_gc_config());
    Ok(RepoRegistry::open(
        registry_config,
        Arc::new(sace_mcp::SystemClock),
    )?)
}

async fn managed_shutdown() {
    if let Some(path) = std::env::var_os("SACE_MANAGED_STOP") {
        let stop = PathBuf::from(path);
        while !stop.is_file() {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    } else {
        std::future::pending::<()>().await;
    }
}

#[cfg(test)]
mod tests;
