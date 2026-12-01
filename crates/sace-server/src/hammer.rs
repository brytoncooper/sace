//! `sace-hammer` (issue #110): a zero-LLM, real-machine synthetic load and chaos harness.
//!
//! Drives 1..2,000+ concurrent virtual agents (plain Tokio tasks, no model in the loop) against a
//! live `sace-server` over the real MCP Streamable HTTP transport (hyper HTTP/1.1 keep-alive,
//! `tokio-rustls` for `https://`). Every agent runs the whole agent loop: `initialize`, fast AST
//! reads (`list_containers`, `read_symbols`, `grep_graph`), `begin_tx`, `stage_batch` (its own
//! valid edits plus a configured share of deliberately broken poison edits and of shared-symbol
//! conflicts), `preview_tx` / `diff_tx`, `commit` under an `Idempotency-Key` (periodically
//! replayed) and optionally `run_tests`. Replies may be JSON or SSE; `429` / `503` honor
//! `Retry-After`.
//!
//! Built-in invariant checkers feed a [`HammerReport`]: tx aliasing across live agents, poison
//! edits that landed, duplicate commits on an idempotent replay, adapter broken pipes, and
//! sessions that survived or were lost across a server restart, plus per-lane latency
//! percentiles, commits per minute, estimated lines per hour and an HTTP status breakdown.
//!
//! Agent edits are Python (`<scratch-dir>/agent_NNNN.py` and `<scratch-dir>/shared.py`), so the
//! target repo must route `.py` files to SACE's Python adapter.

use bytes::Bytes;
use http::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HOST, RETRY_AFTER};
use http::{Method, Request, StatusCode};
use http_body_util::{BodyExt, Full, Limited};
use hyper::client::conn::http1::SendRequest;
use hyper_util::rt::TokioIo;
use rustls::pki_types::ServerName;
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::fmt::{self, Write as _};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tokio_rustls::TlsConnector;

/// Default `--poison-pct`: share of iterations that stage a deliberately broken edit.
pub const DEFAULT_POISON_PCT: u8 = 15;

/// Default `--conflict-pct`: share of valid commits that also write the shared symbol.
pub const DEFAULT_CONFLICT_PCT: u8 = 10;

/// Default `--branch`: the scratch ref every virtual agent commits to.
pub const DEFAULT_BRANCH: &str = "hammer-bench";

/// Concurrent `initialize` handshakes (below the 128-deep macOS listen backlog).
const CONNECT_CONCURRENCY: usize = 64;

/// Largest response body the client buffers.
const MAX_BODY_BYTES: usize = 32 * 1024 * 1024;

/// Latency samples kept per lane (a ring buffer beyond this).
const MAX_LATENCY_SAMPLES: usize = 200_000;

/// Violation and error messages kept verbatim in the report.
const MAX_SAMPLES_KEPT: usize = 32;

/// Upper bound on one honored `Retry-After`.
const MAX_RETRY_AFTER: Duration = Duration::from_secs(30);

/// Attempts for transport failures, timeouts and lost sessions.
const TRANSPORT_ATTEMPTS: u32 = 8;

/// Attempts for `429` / `503` answers.
const RATE_LIMIT_ATTEMPTS: u32 = 60;

/// Attempts for `409` (tx busy, or the same `Idempotency-Key` still executing).
const BUSY_ATTEMPTS: u32 = 10;

/// `mixed` mode runs `--test-cmd` every this many iterations.
const TEST_EVERY: u64 = 5;

/// Commit cycles also call `diff_tx` every this many iterations.
const DIFF_EVERY: u64 = 3;

/// Pause between `restart-check` iterations, so a restart window spans many probes.
const RESTART_CHECK_PACE: Duration = Duration::from_millis(250);

/// Extra time past the run deadline before still-running agents are aborted.
const GRACE: Duration = Duration::from_secs(30);

/// Longest accepted `--duration-secs` (30 days).
const MAX_DURATION: Duration = Duration::from_hours(30 * 24);

/// Display name of the symbol conflicting agents all write.
const SHARED_SYMBOL: &str = "hammer_shared";

/// Prefix of every per-agent symbol name (`hammer_a0007`).
const AGENT_PREFIX: &str = "hammer_a";

/// Placeholder for absent JSON fields.
static NULL: Value = Value::Null;

/// Workload shape of one hammer run (`--mode`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HammerMode {
    /// Fast reads, valid commits, poison edits, shared-symbol conflicts and optional tests.
    Mixed,
    /// Fast AST reads only.
    FastOnly,
    /// Valid commits only (with `--conflict-pct` shared-symbol conflicts).
    CommitStorm,
    /// `run_tests` of `--test-cmd` only.
    TestStorm,
    /// Every commit attempt is a deliberately broken edit.
    PoisonCommits,
    /// Paced reads and commits that track sessions across a server restart.
    RestartCheck,
}

impl HammerMode {
    /// The `--mode` spelling.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Mixed => "mixed",
            Self::FastOnly => "fast-only",
            Self::CommitStorm => "commit-storm",
            Self::TestStorm => "test-storm",
            Self::PoisonCommits => "poison-commits",
            Self::RestartCheck => "restart-check",
        }
    }

    /// Whether agents of this mode commit (and so need their own symbol and the shared one).
    const fn commits(self) -> bool {
        !matches!(self, Self::FastOnly | Self::TestStorm)
    }
}

impl FromStr for HammerMode {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "mixed" => Ok(Self::Mixed),
            "fast-only" | "fast" => Ok(Self::FastOnly),
            "commit-storm" => Ok(Self::CommitStorm),
            "test-storm" => Ok(Self::TestStorm),
            "poison-commits" | "poison" => Ok(Self::PoisonCommits),
            "restart-check" => Ok(Self::RestartCheck),
            other => Err(format!(
                "unknown --mode `{other}` (mixed | fast-only | commit-storm | test-storm | \
                 poison-commits | restart-check)"
            )),
        }
    }
}

/// One hammer run's configuration (the parsed `sace-hammer` command line).
#[derive(Clone)]
pub struct HammerConfig {
    /// Server base URL (`http://host:port` or `https://host:port`); a URL already ending in
    /// `/v1/repos/{repo}/mcp` is used verbatim.
    pub url: String,
    /// Repo id served by the server.
    pub repo: String,
    /// Bearer tokens, assigned to virtual agents round-robin. The server caps MCP sessions per
    /// agent identity, so runs far beyond 500 agents want several tokens.
    pub tokens: Vec<String>,
    /// PEM bundle of trusted CA certificates (required for `https://`).
    pub ca_pem: Option<PathBuf>,
    /// Concurrent virtual agents (one Tokio task each).
    pub agents: usize,
    /// Wall-clock run length (`0` = until `max_iterations`).
    pub duration: Duration,
    /// Stop every agent after this many iterations (`None` = run until `duration`).
    pub max_iterations: Option<u64>,
    /// Scratch ref every agent commits to.
    pub branch: String,
    /// Create `branch` from `base_ref` first (an existing branch is reused).
    pub create_branch: bool,
    /// Ref a created `branch` forks from (`main`, `origin-main`, ...).
    pub base_ref: String,
    /// Workload shape.
    pub mode: HammerMode,
    /// Share (0..=100) of iterations that stage a deliberately broken edit.
    pub poison_pct: u8,
    /// Share (0..=100) of valid commits that also write the shared symbol.
    pub conflict_pct: u8,
    /// `run_tests` command and arguments (no shell).
    pub test_cmd: Option<Vec<String>>,
    /// Replay every n-th landed commit of an agent with its `Idempotency-Key` (`0` = never).
    pub replay_every: u64,
    /// Repo directory the agents' Python files live in.
    pub scratch_dir: String,
    /// Per-request timeout.
    pub request_timeout: Duration,
    /// Seed of the per-agent dice (poison / conflict rolls).
    pub seed: u64,
    /// Print the report as JSON instead of the human scorecard.
    pub json: bool,
}

impl Default for HammerConfig {
    fn default() -> Self {
        Self {
            url: "http://127.0.0.1:8443".to_string(),
            repo: String::new(),
            tokens: Vec::new(),
            ca_pem: None,
            agents: 100,
            duration: Duration::from_mins(1),
            max_iterations: None,
            branch: DEFAULT_BRANCH.to_string(),
            create_branch: false,
            base_ref: "main".to_string(),
            mode: HammerMode::Mixed,
            poison_pct: DEFAULT_POISON_PCT,
            conflict_pct: DEFAULT_CONFLICT_PCT,
            test_cmd: None,
            replay_every: 4,
            scratch_dir: "hammer".to_string(),
            request_timeout: Duration::from_mins(5),
            seed: 0x5ACE,
            json: false,
        }
    }
}

impl fmt::Debug for HammerConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HammerConfig")
            .field("url", &self.url)
            .field("repo", &self.repo)
            .field("tokens", &format_args!("<{} redacted>", self.tokens.len()))
            .field("agents", &self.agents)
            .field("duration", &self.duration)
            .field("max_iterations", &self.max_iterations)
            .field("branch", &self.branch)
            .field("mode", &self.mode)
            .field("poison_pct", &self.poison_pct)
            .field("conflict_pct", &self.conflict_pct)
            .finish_non_exhaustive()
    }
}

/// `sace-hammer --help` text.
pub fn usage() -> &'static str {
    r"usage: sace-hammer --url <http(s)://host:port> --repo <repo> [--token <token>]... [options]

Zero-LLM synthetic load and chaos harness for a live sace-server (MCP Streamable HTTP).

  --url <url>            server base URL (default http://127.0.0.1:8443)
  --repo <repo>          repo id to hammer (required)
  --token <t[,t2]>       bearer token(s), repeatable; falls back to SACE_TOKEN (comma-separated)
  --ca <pem>             CA bundle for https:// endpoints
  --agents <n>           concurrent virtual agents (default 100)
  --duration-secs <s>    run length in seconds (default 60; 0 = until --iterations)
  --iterations <n>       stop each agent after n iterations
  --branch <ref>         scratch branch to commit to (default hammer-bench)
  --create-branch        create --branch from --base-ref first (reuses an existing one)
  --base-ref <ref>       base of --create-branch (default main; e.g. origin-main)
  --mode <mode>          mixed | fast-only | commit-storm | test-storm | poison-commits |
                         restart-check (default mixed)
  --poison-pct <0..100>  share of iterations staging a broken edit (default 15)
  --conflict-pct <0..100> share of commits also writing the shared symbol (default 10)
  --test-cmd <cmd>       run_tests command, e.g. 'cargo test -p sace-model'
  --replay-every <n>     replay every n-th landed commit's Idempotency-Key (default 4, 0 = off)
  --scratch-dir <dir>    repo directory for the agents' Python files (default hammer)
  --timeout-secs <s>     per-request timeout (default 300)
  --seed <n>             dice seed (default 23246)
  --json                 print the report as JSON

Exit status: 0 = PASS, 1 = FAIL (an invariant was violated or nothing landed), 2 = usage error."
}

/// Parse `sace-hammer` arguments (program name excluded). `env_token` is `SACE_TOKEN`, used when
/// no `--token` is given. `--flag value` and `--flag=value` are both accepted.
pub fn parse_args<I>(args: I, env_token: Option<String>) -> Result<HammerConfig, String>
where
    I: IntoIterator<Item = String>,
{
    let mut cfg = HammerConfig::default();
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        let inline = arg
            .split_once('=')
            .filter(|(flag, _)| flag.starts_with("--"))
            .map(|(flag, value)| (flag.to_string(), value.to_string()));
        let (flag, inline) = match inline {
            Some((flag, value)) => (flag, Some(value)),
            None => (arg, None),
        };
        apply_flag(&mut cfg, &flag, inline.as_deref(), &mut args)?;
    }
    finish_config(cfg, env_token)
}

/// Apply one command-line flag; `inline` is the `--flag=value` value, else the value is taken
/// from `rest`.
fn apply_flag(
    cfg: &mut HammerConfig,
    flag: &str,
    inline: Option<&str>,
    rest: &mut dyn Iterator<Item = String>,
) -> Result<(), String> {
    let mut value = || {
        inline
            .map(str::to_string)
            .or_else(|| rest.next())
            .ok_or_else(|| format!("`{flag}` needs a value"))
    };
    match flag {
        "--url" => cfg.url = value()?,
        "--repo" => cfg.repo = value()?,
        "--token" => cfg.tokens.extend(split_list(&value()?)),
        "--ca" | "--ca-pem" => cfg.ca_pem = Some(PathBuf::from(value()?)),
        "--agents" => cfg.agents = parse_number(flag, &value()?)?,
        "--duration-secs" => cfg.duration = Duration::from_secs(parse_number(flag, &value()?)?),
        "--iterations" => cfg.max_iterations = Some(parse_number(flag, &value()?)?),
        "--branch" => cfg.branch = value()?,
        "--create-branch" => cfg.create_branch = true,
        "--base-ref" => cfg.base_ref = value()?,
        "--mode" => cfg.mode = value()?.parse()?,
        "--poison-pct" => cfg.poison_pct = parse_pct(flag, &value()?)?,
        "--conflict-pct" => cfg.conflict_pct = parse_pct(flag, &value()?)?,
        "--test-cmd" => {
            let words: Vec<String> = value()?.split_whitespace().map(str::to_string).collect();
            if words.is_empty() {
                return Err("`--test-cmd` needs a command".to_string());
            }
            cfg.test_cmd = Some(words);
        }
        "--replay-every" => cfg.replay_every = parse_number(flag, &value()?)?,
        "--scratch-dir" => cfg.scratch_dir = value()?.trim_matches('/').to_string(),
        "--timeout-secs" => {
            cfg.request_timeout = Duration::from_secs(parse_number(flag, &value()?)?);
        }
        "--seed" => cfg.seed = parse_number(flag, &value()?)?,
        "--json" => cfg.json = true,
        "-h" | "--help" => return Err(usage().to_string()),
        other => return Err(format!("unknown argument `{other}` (see --help)")),
    }
    Ok(())
}

/// Validate a parsed configuration and fill `tokens` from `env_token` when no `--token` was given.
fn finish_config(mut cfg: HammerConfig, env_token: Option<String>) -> Result<HammerConfig, String> {
    if cfg.tokens.is_empty()
        && let Some(env) = env_token
    {
        cfg.tokens.extend(split_list(&env));
    }
    if cfg.tokens.is_empty() {
        return Err("missing --token (or the SACE_TOKEN environment variable)".to_string());
    }
    if cfg.repo.trim().is_empty() {
        return Err("missing --repo".to_string());
    }
    if cfg.agents == 0 {
        return Err("--agents must be at least 1".to_string());
    }
    if cfg.branch.trim().is_empty() || cfg.scratch_dir.is_empty() {
        return Err("--branch and --scratch-dir must not be empty".to_string());
    }
    if cfg.mode == HammerMode::TestStorm && cfg.test_cmd.is_none() {
        return Err("--mode test-storm needs --test-cmd".to_string());
    }
    if cfg.duration.is_zero() && cfg.max_iterations.is_none() {
        return Err("--duration-secs must be > 0 unless --iterations is given".to_string());
    }
    if cfg.request_timeout.is_zero() {
        return Err("--timeout-secs must be > 0".to_string());
    }
    cfg.duration = cfg.duration.min(MAX_DURATION);
    Endpoint::parse(&cfg.url, &cfg.repo)?;
    Ok(cfg)
}

/// Parse a non-negative integer flag value.
fn parse_number<T: FromStr>(flag: &str, raw: &str) -> Result<T, String> {
    raw.trim()
        .parse()
        .map_err(|_| format!("`{flag}` expects a non-negative integer, got `{raw}`"))
}

/// Parse a percentage flag value (`0..=100`).
fn parse_pct(flag: &str, raw: &str) -> Result<u8, String> {
    let pct: u8 = parse_number(flag, raw)?;
    if pct > 100 {
        return Err(format!("`{flag}` must be within 0..=100, got {pct}"));
    }
    Ok(pct)
}

/// Split a comma-separated list, dropping blanks.
fn split_list(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(str::to_string)
        .collect()
}

/// MCP session header (`Mcp-Session-Id`).
const SESSION_HEADER: &str = "mcp-session-id";

/// Exactly-once header honored by `tools/call`.
const IDEMPOTENCY_HEADER: &str = "idempotency-key";

/// MCP protocol version sent on `initialize`.
const PROTOCOL_VERSION: &str = "2025-03-26";

/// The MCP endpoint a hammer run talks to.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Endpoint {
    tls: bool,
    host: String,
    port: u16,
    /// `host[:port]` as sent in `Host`.
    authority: String,
    /// `/v1/repos/{repo}/mcp` (plus any base path of the URL).
    mcp_path: String,
}

impl Endpoint {
    /// Parse a server base URL; the repo's MCP path is appended unless the URL already ends in
    /// `/mcp`.
    fn parse(base_url: &str, repo: &str) -> Result<Self, String> {
        let trimmed = base_url.trim();
        let (tls, rest) = if let Some(rest) = trimmed.strip_prefix("https://") {
            (true, rest)
        } else if let Some(rest) = trimmed.strip_prefix("http://") {
            (false, rest)
        } else {
            return Err(format!(
                "--url `{base_url}` must start with http:// or https://"
            ));
        };
        let (authority, path) = match rest.find('/') {
            Some(at) => rest.split_at(at),
            None => (rest, ""),
        };
        if authority.is_empty() {
            return Err(format!("--url `{base_url}` has no host"));
        }
        let (host, port) = split_host_port(authority, if tls { 443 } else { 80 })?;
        let path = path.trim_end_matches('/');
        let mcp_path = if path.ends_with("/mcp") {
            path.to_string()
        } else {
            format!("{path}/v1/repos/{repo}/mcp")
        };
        Ok(Self {
            tls,
            host,
            port,
            authority: authority.to_string(),
            mcp_path,
        })
    }
}

/// Split `host[:port]` (IPv6 hosts in brackets) into host and port.
fn split_host_port(authority: &str, default_port: u16) -> Result<(String, u16), String> {
    let bad_port = || format!("invalid port in `{authority}`");
    if let Some(bracketed) = authority.strip_prefix('[') {
        let (host, tail) = bracketed
            .split_once(']')
            .ok_or_else(|| format!("unterminated IPv6 host in `{authority}`"))?;
        let port = match tail.strip_prefix(':') {
            Some(port) => port.parse().map_err(|_| bad_port())?,
            None if tail.is_empty() => default_port,
            None => return Err(bad_port()),
        };
        return Ok((host.to_string(), port));
    }
    match authority.rsplit_once(':') {
        Some((host, port)) => Ok((host.to_string(), port.parse().map_err(|_| bad_port())?)),
        None => Ok((authority.to_string(), default_port)),
    }
}

/// rustls client configuration trusting exactly the certificates of `ca_pem` (this build ships
/// no public root store, so `https://` endpoints need the bundle).
fn tls_client_config(ca_pem: Option<&Path>) -> Result<Arc<rustls::ClientConfig>, String> {
    let path = ca_pem.ok_or_else(|| {
        "https:// endpoints need --ca <pem> (no public root store is bundled)".to_string()
    })?;
    let pem = std::fs::read(path).map_err(|e| format!("reading {}: {e}", path.display()))?;
    let mut roots = rustls::RootCertStore::empty();
    for cert in rustls_pemfile::certs(&mut pem.as_slice()) {
        let cert = cert.map_err(|e| format!("parsing {}: {e}", path.display()))?;
        roots
            .add(cert)
            .map_err(|e| format!("trusting a CA of {}: {e}", path.display()))?;
    }
    if roots.is_empty() {
        return Err(format!("{} holds no PEM certificate", path.display()));
    }
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| format!("TLS configuration: {e}"))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(Arc::new(config))
}

/// Connection factory shared by every virtual agent.
struct Transport {
    endpoint: Endpoint,
    tls: Option<TlsConnector>,
    timeout: Duration,
}

impl Transport {
    fn new(cfg: &HammerConfig) -> Result<Self, String> {
        let endpoint = Endpoint::parse(&cfg.url, &cfg.repo)?;
        let tls = if endpoint.tls {
            Some(TlsConnector::from(tls_client_config(
                cfg.ca_pem.as_deref(),
            )?))
        } else {
            None
        };
        Ok(Self {
            endpoint,
            tls,
            timeout: cfg.request_timeout,
        })
    }

    /// Open one HTTP/1.1 connection (TLS when the endpoint is `https://`).
    async fn connect(&self) -> Result<SendRequest<Full<Bytes>>, HammerError> {
        let endpoint = &self.endpoint;
        let tcp = TcpStream::connect((endpoint.host.as_str(), endpoint.port))
            .await
            .map_err(|e| HammerError::Transport(format!("connect {}: {e}", endpoint.authority)))?;
        // Latency matters more than packet count for small JSON-RPC requests.
        tcp.set_nodelay(true)
            .map_err(|e| HammerError::Transport(format!("set_nodelay: {e}")))?;
        match &self.tls {
            Some(connector) => {
                let name = ServerName::try_from(endpoint.host.clone())
                    .map_err(|e| HammerError::Transport(format!("TLS server name: {e}")))?;
                let stream = connector
                    .connect(name, tcp)
                    .await
                    .map_err(|e| HammerError::Transport(format!("TLS handshake: {e}")))?;
                handshake(TokioIo::new(stream)).await
            }
            None => handshake(TokioIo::new(tcp)).await,
        }
    }
}

/// HTTP/1.1 client handshake over `io`; the connection task runs until the sender is dropped.
async fn handshake<T>(io: TokioIo<T>) -> Result<SendRequest<Full<Bytes>>, HammerError>
where
    T: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (sender, connection) = hyper::client::conn::http1::handshake(io)
        .await
        .map_err(|e| HammerError::Transport(error_chain(&e)))?;
    tokio::spawn(async move {
        // A dropped or reset connection surfaces on the sender's next request.
        let _closed = connection.await;
    });
    Ok(sender)
}

/// Why one MCP request failed.
#[derive(Debug, Clone)]
enum HammerError {
    /// Connect, handshake or mid-request failure (the server is down or restarting).
    Transport(String),
    /// No answer within `--timeout-secs`.
    Timeout,
    /// The server no longer knows the session (`404`): re-`initialize`.
    SessionLost,
    /// A non-success HTTP answer.
    Http {
        status: u16,
        retry_after: Option<Duration>,
        body: String,
    },
    /// A malformed reply, a JSON-RPC error or a refused setup step.
    Protocol(String),
}

impl fmt::Display for HammerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Transport(e) => write!(f, "transport: {e}"),
            Self::Timeout => f.write_str("request timed out"),
            Self::SessionLost => f.write_str("MCP session lost (404)"),
            Self::Http { status, body, .. } => write!(f, "http {status}: {body}"),
            Self::Protocol(e) => write!(f, "protocol: {e}"),
        }
    }
}

/// How long to wait before retrying after `error` on attempt `attempt` (1-based), or `None`
/// when the error is final.
fn retry_delay(error: &HammerError, attempt: u32) -> Option<Duration> {
    match error {
        HammerError::Transport(_) | HammerError::Timeout => {
            (attempt < TRANSPORT_ATTEMPTS).then(|| backoff(attempt))
        }
        HammerError::SessionLost => (attempt < TRANSPORT_ATTEMPTS).then_some(Duration::ZERO),
        HammerError::Http {
            status: 429 | 503,
            retry_after,
            ..
        } => (attempt < RATE_LIMIT_ATTEMPTS).then(|| {
            retry_after
                .unwrap_or_else(|| backoff(attempt))
                .min(MAX_RETRY_AFTER)
        }),
        HammerError::Http { status: 409, .. } => {
            (attempt < BUSY_ATTEMPTS).then(|| backoff(attempt))
        }
        HammerError::Http { .. } | HammerError::Protocol(_) => None,
    }
}

/// Exponential backoff: 50 ms doubling per attempt, capped at 3 s.
fn backoff(attempt: u32) -> Duration {
    Duration::from_millis(50u64.saturating_mul(1u64 << attempt.min(6))).min(Duration::from_secs(3))
}

/// `error` and every `source()` below it, joined with `: ` (so `Broken pipe` is visible).
fn error_chain(error: &dyn std::error::Error) -> String {
    let mut text = error.to_string();
    let mut source = error.source();
    while let Some(inner) = source {
        text.push_str(": ");
        text.push_str(&inner.to_string());
        source = inner.source();
    }
    text
}

/// Whether an error payload reports a broken adapter pipe.
fn contains_broken_pipe(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("broken pipe") || lower.contains("adapter write error")
}

/// At most `max_chars` characters of `text` (an ellipsis marks the cut).
fn truncate(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let mut cut: String = text.chars().take(max_chars).collect();
    cut.push_str("...");
    cut
}

/// A short rendering of a JSON value for messages.
fn short(value: &Value) -> String {
    truncate(&value.to_string(), 400)
}

/// Latency lane of a tool call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Lane {
    /// Graph reads (`list_containers`, `read_symbols`, `grep_graph`, `read_container`).
    FastAst,
    /// Transaction and compile-gated calls (`begin_tx` .. `commit`).
    Compile,
    /// `run_tests`.
    Test,
}

impl Lane {
    const fn name(self) -> &'static str {
        match self {
            Self::FastAst => "fast_ast",
            Self::Compile => "compile",
            Self::Test => "test",
        }
    }
}

/// Latency percentiles of one lane, in milliseconds.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LaneStats {
    pub count: u64,
    pub p50_ms: f64,
    pub p95_ms: f64,
    pub p99_ms: f64,
    pub max_ms: f64,
}

/// Latency samples (microseconds) of one lane: exact up to [`MAX_LATENCY_SAMPLES`], then a ring.
#[derive(Debug, Default)]
struct LaneSamples {
    samples: Vec<u64>,
    cursor: usize,
    count: u64,
    max: u64,
}

impl LaneSamples {
    fn record(&mut self, micros: u64) {
        self.count = self.count.saturating_add(1);
        self.max = self.max.max(micros);
        if self.samples.len() < MAX_LATENCY_SAMPLES {
            self.samples.push(micros);
            return;
        }
        if let Some(slot) = self.samples.get_mut(self.cursor) {
            *slot = micros;
        }
        self.cursor = (self.cursor + 1) % MAX_LATENCY_SAMPLES;
    }

    fn stats(&self) -> LaneStats {
        let mut sorted = self.samples.clone();
        sorted.sort_unstable();
        LaneStats {
            count: self.count,
            p50_ms: micros_to_ms(percentile(&sorted, 50)),
            p95_ms: micros_to_ms(percentile(&sorted, 95)),
            p99_ms: micros_to_ms(percentile(&sorted, 99)),
            max_ms: micros_to_ms(self.max),
        }
    }
}

/// Nearest-rank `pct` percentile of an ascending slice (`0` when empty).
fn percentile(sorted: &[u64], pct: usize) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let index = (sorted.len() - 1) * pct.min(100) / 100;
    sorted.get(index).copied().unwrap_or(0)
}

#[allow(
    clippy::cast_precision_loss,
    reason = "report latencies are approximate by design"
)]
fn micros_to_ms(micros: u64) -> f64 {
    micros as f64 / 1000.0
}

#[allow(
    clippy::cast_precision_loss,
    reason = "report rates are approximate by design"
)]
fn per_second(count: u64, elapsed: Duration) -> f64 {
    let secs = elapsed.as_secs_f64();
    if secs > 0.0 { count as f64 / secs } else { 0.0 }
}

/// Every counter a run reports.
#[derive(Debug, Default)]
struct Counters {
    requests: AtomicU64,
    fast_ops: AtomicU64,
    commits_attempted: AtomicU64,
    commits_landed: AtomicU64,
    commits_rejected: AtomicU64,
    conflicts: AtomicU64,
    conflicts_recovered: AtomicU64,
    stage_rejected: AtomicU64,
    poison_attempts: AtomicU64,
    poison_rejected: AtomicU64,
    poison_commit_accepted: AtomicU64,
    idempotency_replays: AtomicU64,
    idempotency_replay_errors: AtomicU64,
    idempotency_violations: AtomicU64,
    tx_aliasing_violations: AtomicU64,
    broken_pipe_errors: AtomicU64,
    transport_errors: AtomicU64,
    rate_limited: AtomicU64,
    sessions_initialized: AtomicU64,
    sessions_survived_restart: AtomicU64,
    sessions_lost_on_restart: AtomicU64,
    tests_run: AtomicU64,
    tests_failed: AtomicU64,
    agents_failed: AtomicU64,
    cycle_errors: AtomicU64,
    lines_committed: AtomicU64,
}

/// Shared measurement and invariant state of one run.
#[derive(Debug, Default)]
struct Recorder {
    c: Counters,
    lanes: Mutex<BTreeMap<Lane, LaneSamples>>,
    http_status: Mutex<BTreeMap<String, u64>>,
    /// `tx_id` -> the agent currently holding it (aliasing detector).
    live_txs: Mutex<BTreeMap<u64, usize>>,
    violations: Mutex<Vec<String>>,
    errors: Mutex<Vec<String>>,
}

impl Recorder {
    fn bump(counter: &AtomicU64) {
        Self::add(counter, 1);
    }

    fn add(counter: &AtomicU64, n: u64) {
        counter.fetch_add(n, Ordering::Relaxed);
    }

    fn latency(&self, lane: Lane, elapsed: Duration) {
        let micros = u64::try_from(elapsed.as_micros()).unwrap_or(u64::MAX);
        lock(&self.lanes).entry(lane).or_default().record(micros);
    }

    fn status(&self, key: String) {
        *lock(&self.http_status).entry(key).or_insert(0) += 1;
    }

    /// Count an invariant violation on `counter` and keep its message.
    fn violation(&self, counter: &AtomicU64, message: String) {
        Self::bump(counter);
        push_capped(&self.violations, message);
    }

    /// Count a failed agent iteration (not an invariant violation) and keep its message.
    fn error(&self, message: String) {
        Self::bump(&self.c.cycle_errors);
        push_capped(&self.errors, message);
    }

    /// Record that `agent` holds `tx_id`; returns the OTHER live agent already holding it.
    fn claim_tx(&self, tx_id: u64, agent: usize) -> Option<usize> {
        let mut live = lock(&self.live_txs);
        let holder = live.get(&tx_id).copied();
        match holder {
            Some(other) if other != agent => Some(other),
            _ => {
                live.insert(tx_id, agent);
                None
            }
        }
    }

    fn release_tx(&self, tx_id: u64, agent: usize) {
        let mut live = lock(&self.live_txs);
        if live.get(&tx_id) == Some(&agent) {
            live.remove(&tx_id);
        }
    }
}

/// Lock `mutex`, recovering the data of a poisoned lock (counters stay meaningful).
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Keep `message` unless [`MAX_SAMPLES_KEPT`] messages are already kept.
fn push_capped(list: &Mutex<Vec<String>>, message: String) {
    let mut list = lock(list);
    if list.len() < MAX_SAMPLES_KEPT {
        list.push(message);
    }
}

/// `SplitMix64`: the deterministic per-agent dice.
#[derive(Debug, Clone)]
struct SplitMix(u64);

impl SplitMix {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// `true` with probability `pct` percent.
    fn percent(&mut self, pct: u8) -> bool {
        self.next_u64() % 100 < u64::from(pct)
    }
}

/// Per-call options.
#[derive(Debug, Clone, Copy, Default)]
struct CallOpts<'a> {
    /// Sent as `Idempotency-Key` (and reused verbatim by every retry).
    idempotency_key: Option<&'a str>,
    /// Ask for a live SSE reply (`params._meta.progressToken`).
    stream: bool,
}

/// One buffered HTTP answer.
struct RawResponse {
    status: StatusCode,
    retry_after: Option<Duration>,
    session: Option<String>,
    event_stream: bool,
    body: Bytes,
}

/// The SACE tool envelope `{ ok, warnings, result | error }` of one `tools/call`.
#[derive(Debug, Clone)]
struct ToolOutcome {
    ok: bool,
    envelope: Value,
}

impl ToolOutcome {
    fn result(&self) -> &Value {
        self.envelope.get("result").unwrap_or(&NULL)
    }
}

/// One virtual agent's MCP Streamable HTTP client: a keep-alive connection, its session and the
/// restart bookkeeping.
struct McpConn {
    transport: Arc<Transport>,
    token: String,
    sender: Option<SendRequest<Full<Bytes>>>,
    session: Option<String>,
    next_id: u64,
    /// A transport failure happened since the last successful request (the server may have
    /// restarted under this session).
    outage: bool,
}

impl McpConn {
    fn new(transport: Arc<Transport>, token: String) -> Self {
        Self {
            transport,
            token,
            sender: None,
            session: None,
            next_id: 1,
            outage: false,
        }
    }

    fn build_request(
        &self,
        method: &Method,
        payload: Bytes,
        idempotency_key: Option<&str>,
    ) -> Result<Request<Full<Bytes>>, HammerError> {
        let endpoint = &self.transport.endpoint;
        let mut builder = Request::builder()
            .method(method.clone())
            .uri(endpoint.mcp_path.as_str())
            .header(HOST, endpoint.authority.as_str())
            .header(AUTHORIZATION, format!("Bearer {}", self.token))
            .header(ACCEPT, "application/json, text/event-stream");
        if !payload.is_empty() {
            builder = builder.header(CONTENT_TYPE, "application/json");
        }
        if let Some(session) = &self.session {
            builder = builder.header(SESSION_HEADER, session.as_str());
        }
        if let Some(key) = idempotency_key {
            builder = builder.header(IDEMPOTENCY_HEADER, key);
        }
        builder
            .body(Full::new(payload))
            .map_err(|e| HammerError::Protocol(format!("building the request: {e}")))
    }

    /// One HTTP exchange on the kept-alive connection (reconnecting when it is gone). A request
    /// that fails on a REUSED connection the server already closed is retried once on a fresh one.
    async fn exchange(
        &mut self,
        method: &Method,
        body: Option<&Value>,
        idempotency_key: Option<&str>,
    ) -> Result<RawResponse, HammerError> {
        let payload = body.map_or_else(Bytes::new, |b| Bytes::from(b.to_string()));
        let mut retried = false;
        loop {
            let (mut sender, reused) = match self.sender.take() {
                Some(sender) => (sender, true),
                None => (self.transport.connect().await?, false),
            };
            if sender.ready().await.is_err() {
                if reused && !retried {
                    retried = true;
                    continue;
                }
                return Err(HammerError::Transport("connection closed".to_string()));
            }
            let request = self.build_request(method, payload.clone(), idempotency_key)?;
            let sent =
                tokio::time::timeout(self.transport.timeout, send_and_read(&mut sender, request));
            match sent.await {
                Err(_elapsed) => return Err(HammerError::Timeout),
                Ok(Err(HammerError::Transport(e)))
                    if reused && !retried && (e.contains("closed") || e.contains("canceled")) =>
                {
                    retried = true;
                }
                Ok(Err(e)) => return Err(e),
                Ok(Ok(response)) => {
                    self.sender = Some(sender);
                    return Ok(response);
                }
            }
        }
    }

    /// [`Self::exchange`] plus bookkeeping: request / status counters, broken-pipe scan of error
    /// bodies, restart tracking, and the mapping of non-success answers to [`HammerError`].
    async fn send(
        &mut self,
        rec: &Recorder,
        method: &Method,
        body: Option<&Value>,
        idempotency_key: Option<&str>,
    ) -> Result<RawResponse, HammerError> {
        Recorder::bump(&rec.c.requests);
        let had_session = self.session.is_some();
        let response = match self.exchange(method, body, idempotency_key).await {
            Ok(response) => response,
            Err(e) => {
                rec.status(
                    if matches!(e, HammerError::Timeout) {
                        "timeout"
                    } else {
                        "transport_error"
                    }
                    .to_string(),
                );
                Recorder::bump(&rec.c.transport_errors);
                if matches!(e, HammerError::Transport(_)) {
                    self.outage = true;
                    self.sender = None;
                }
                return Err(e);
            }
        };
        rec.status(response.status.as_u16().to_string());
        if response.status.is_success() {
            if self.outage && had_session {
                self.outage = false;
                Recorder::bump(&rec.c.sessions_survived_restart);
            }
            return Ok(response);
        }
        let text = String::from_utf8_lossy(&response.body).into_owned();
        if contains_broken_pipe(&text) {
            rec.violation(
                &rec.c.broken_pipe_errors,
                format!("http {}: {}", response.status, truncate(&text, 400)),
            );
        }
        if response.status == StatusCode::NOT_FOUND && had_session {
            if self.outage {
                self.outage = false;
                Recorder::bump(&rec.c.sessions_lost_on_restart);
            }
            self.session = None;
            return Err(HammerError::SessionLost);
        }
        if response.status == StatusCode::TOO_MANY_REQUESTS {
            Recorder::bump(&rec.c.rate_limited);
        }
        Err(HammerError::Http {
            status: response.status.as_u16(),
            retry_after: response.retry_after,
            body: truncate(&text, 2048),
        })
    }

    /// `initialize` (capturing `Mcp-Session-Id`) + `notifications/initialized`.
    async fn initialize(&mut self, rec: &Recorder) -> Result<(), HammerError> {
        self.session = None;
        let init = json!({
            "jsonrpc": "2.0", "id": 0, "method": "initialize",
            "params": {
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": {},
                "clientInfo": { "name": "sace-hammer", "version": env!("CARGO_PKG_VERSION") },
            },
        });
        let response = self.send(rec, &Method::POST, Some(&init), None).await?;
        let session = response.session.ok_or_else(|| {
            HammerError::Protocol("initialize assigned no Mcp-Session-Id".to_string())
        })?;
        self.session = Some(session);
        Recorder::bump(&rec.c.sessions_initialized);
        let note = json!({ "jsonrpc": "2.0", "method": "notifications/initialized" });
        self.send(rec, &Method::POST, Some(&note), None).await?;
        Ok(())
    }

    /// Initialize a session, retrying transient failures.
    async fn ensure_session(&mut self, rec: &Recorder) -> Result<(), HammerError> {
        let mut attempt = 0;
        while self.session.is_none() {
            attempt += 1;
            if let Err(e) = self.initialize(rec).await {
                let Some(delay) = retry_delay(&e, attempt) else {
                    return Err(e);
                };
                tokio::time::sleep(delay).await;
            }
        }
        Ok(())
    }

    /// One `tools/call`, timed into `lane`, retried on transient failures (`429` / `503` honor
    /// `Retry-After`; a lost session is re-initialized).
    #[expect(
        clippy::disallowed_methods,
        reason = "benchmark latency timing of a client-side load harness, never replayed"
    )]
    async fn call(
        &mut self,
        rec: &Recorder,
        lane: Lane,
        tool: &str,
        args: &Value,
        opts: CallOpts<'_>,
    ) -> Result<ToolOutcome, HammerError> {
        let started = Instant::now();
        let outcome = Box::pin(self.call_with_retries(rec, tool, args, opts)).await;
        rec.latency(lane, started.elapsed());
        outcome
    }

    async fn call_with_retries(
        &mut self,
        rec: &Recorder,
        tool: &str,
        args: &Value,
        opts: CallOpts<'_>,
    ) -> Result<ToolOutcome, HammerError> {
        let mut attempt = 0;
        loop {
            attempt += 1;
            match self.call_once(rec, tool, args, opts).await {
                Ok(outcome) => return Ok(outcome),
                Err(e) => {
                    let Some(delay) = retry_delay(&e, attempt) else {
                        return Err(e);
                    };
                    tokio::time::sleep(delay).await;
                }
            }
        }
    }

    async fn call_once(
        &mut self,
        rec: &Recorder,
        tool: &str,
        args: &Value,
        opts: CallOpts<'_>,
    ) -> Result<ToolOutcome, HammerError> {
        if self.session.is_none() {
            self.initialize(rec).await?;
        }
        let id = self.next_id;
        self.next_id += 1;
        let mut params = json!({ "name": tool, "arguments": args });
        if opts.stream
            && let Some(params) = params.as_object_mut()
        {
            params.insert(
                "_meta".to_string(),
                json!({ "progressToken": format!("hammer-{id}") }),
            );
        }
        let message =
            json!({ "jsonrpc": "2.0", "id": id, "method": "tools/call", "params": params });
        let response = self
            .send(rec, &Method::POST, Some(&message), opts.idempotency_key)
            .await?;
        let envelope = tool_envelope(&rpc_reply(&response)?)?;
        let ok = envelope.get("ok").and_then(Value::as_bool).unwrap_or(false);
        if !ok {
            let error = envelope
                .get("error")
                .map_or_else(String::new, Value::to_string);
            if contains_broken_pipe(&error) {
                rec.violation(
                    &rec.c.broken_pipe_errors,
                    format!("{tool}: {}", truncate(&error, 400)),
                );
            }
        }
        Ok(ToolOutcome { ok, envelope })
    }

    /// `DELETE` the session (the server aborts any tx it still holds).
    async fn close(&mut self, rec: &Recorder) {
        if self.session.is_some() {
            let _closed = self.send(rec, &Method::DELETE, None, None).await;
        }
        self.session = None;
        self.sender = None;
    }
}

/// Send `request` and buffer the whole answer (an SSE stream ends with the final reply).
async fn send_and_read(
    sender: &mut SendRequest<Full<Bytes>>,
    request: Request<Full<Bytes>>,
) -> Result<RawResponse, HammerError> {
    let response = sender
        .send_request(request)
        .await
        .map_err(|e| HammerError::Transport(error_chain(&e)))?;
    let status = response.status();
    let header = |name: &str| {
        response
            .headers()
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string)
    };
    let retry_after = header(RETRY_AFTER.as_str())
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map(Duration::from_secs);
    let session = header(SESSION_HEADER);
    let event_stream = header(CONTENT_TYPE.as_str())
        .is_some_and(|v| v.trim_start().starts_with("text/event-stream"));
    let body = Limited::new(response.into_body(), MAX_BODY_BYTES)
        .collect()
        .await
        .map_err(|e| HammerError::Transport(format!("reading the response body: {e}")))?
        .to_bytes();
    Ok(RawResponse {
        status,
        retry_after,
        session,
        event_stream,
        body,
    })
}

/// The final JSON-RPC reply (a message with an `id` and a `result` or `error`) of a JSON or SSE
/// answer; progress notifications before it are skipped.
fn rpc_reply(response: &RawResponse) -> Result<Value, HammerError> {
    let text = std::str::from_utf8(&response.body)
        .map_err(|e| HammerError::Protocol(format!("non-UTF-8 reply: {e}")))?;
    let messages = if response.event_stream {
        sse_messages(text)
    } else {
        match serde_json::from_str::<Value>(text) {
            Ok(Value::Array(batch)) => batch,
            Ok(single) => vec![single],
            Err(e) => return Err(HammerError::Protocol(format!("invalid JSON reply: {e}"))),
        }
    };
    messages
        .into_iter()
        .rev()
        .find(|m| m.get("id").is_some() && (m.get("result").is_some() || m.get("error").is_some()))
        .ok_or_else(|| HammerError::Protocol("no JSON-RPC reply in the answer".to_string()))
}

/// Every JSON `data:` message of an SSE body (comments, `event:` lines and invalid JSON skipped).
fn sse_messages(text: &str) -> Vec<Value> {
    let mut messages = Vec::new();
    let mut data = String::new();
    let mut flush = |data: &mut String| {
        if !data.is_empty() {
            if let Ok(message) = serde_json::from_str(data) {
                messages.push(message);
            }
            data.clear();
        }
    };
    for line in text.lines() {
        if line.is_empty() {
            flush(&mut data);
        } else if let Some(rest) = line.strip_prefix("data:") {
            if !data.is_empty() {
                data.push('\n');
            }
            data.push_str(rest.strip_prefix(' ').unwrap_or(rest));
        }
    }
    flush(&mut data);
    messages
}

/// The SACE tool envelope carried as `result.content[0].text` of a `tools/call` reply.
fn tool_envelope(reply: &Value) -> Result<Value, HammerError> {
    if let Some(error) = reply.get("error") {
        return Err(HammerError::Protocol(format!(
            "JSON-RPC error: {}",
            short(error)
        )));
    }
    let text = reply
        .pointer("/result/content/0/text")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            HammerError::Protocol(format!(
                "tools/call reply without text content: {}",
                short(reply)
            ))
        })?;
    serde_json::from_str(text)
        .map_err(|e| HammerError::Protocol(format!("tool envelope is not JSON: {e}")))
}

/// State shared by every virtual agent of one run.
struct RunCtx {
    cfg: Arc<HammerConfig>,
    rec: Arc<Recorder>,
    transport: Arc<Transport>,
    /// Symbol id of `<scratch-dir>/shared.py::hammer_shared` (the conflict target).
    shared: Option<String>,
    run_id: String,
    /// `None` = run until `max_iterations`.
    deadline: Option<Instant>,
    connect_gate: Semaphore,
}

/// One virtual agent: its own Python file and function, its session and its dice.
struct Agent {
    ctx: Arc<RunCtx>,
    idx: usize,
    /// `hammer_aNNNN`.
    name: String,
    /// `<scratch-dir>/agent_NNNN.py`.
    path: String,
    /// Symbol id of `name` once it exists on the branch.
    symbol_id: Option<String>,
    conn: McpConn,
    rng: SplitMix,
    iteration: u64,
    landed: u64,
}

impl Agent {
    fn new(ctx: Arc<RunCtx>, idx: usize) -> Self {
        let tokens = &ctx.cfg.tokens;
        let token = tokens
            .get(idx % tokens.len().max(1))
            .cloned()
            .unwrap_or_default();
        let conn = McpConn::new(Arc::clone(&ctx.transport), token);
        let salt = u64::try_from(idx).unwrap_or(u64::MAX).wrapping_add(1);
        let rng = SplitMix(ctx.cfg.seed ^ salt.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        let name = agent_symbol_name(idx);
        let path = format!("{}/agent_{idx:04}.py", ctx.cfg.scratch_dir);
        Self {
            ctx,
            idx,
            name,
            path,
            symbol_id: None,
            conn,
            rng,
            iteration: 0,
            landed: 0,
        }
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "the load harness's wall-clock run deadline, never replayed"
    )]
    fn done(&self) -> bool {
        self.ctx
            .cfg
            .max_iterations
            .is_some_and(|max| self.iteration >= max)
            || self
                .ctx
                .deadline
                .is_some_and(|deadline| Instant::now() >= deadline)
    }

    /// Open the session (bounded concurrency) and find this agent's symbol on the branch.
    async fn start(&mut self) -> Result<(), HammerError> {
        let ctx = Arc::clone(&self.ctx);
        {
            let _permit = ctx.connect_gate.acquire().await;
            self.conn.ensure_session(&ctx.rec).await?;
        }
        if ctx.cfg.mode.commits() {
            self.symbol_id = resolve_symbol(
                &mut self.conn,
                &ctx.rec,
                &ctx.cfg.branch,
                &self.path,
                &self.name,
            )
            .await?;
        }
        Ok(())
    }

    /// One iteration of the configured workload; failures are recorded, never fatal.
    async fn step(&mut self) {
        let ctx = Arc::clone(&self.ctx);
        let outcome = match ctx.cfg.mode {
            HammerMode::FastOnly => self.fast_ops().await,
            HammerMode::CommitStorm => {
                let conflict = self.rng.percent(ctx.cfg.conflict_pct);
                self.commit_cycle(conflict).await
            }
            HammerMode::PoisonCommits => self.poison_cycle().await,
            HammerMode::TestStorm => self.run_tests_op().await,
            HammerMode::Mixed => self.mixed_step().await,
            HammerMode::RestartCheck => {
                let outcome = self.restart_step().await;
                tokio::time::sleep(RESTART_CHECK_PACE).await;
                outcome
            }
        };
        if let Err(e) = outcome {
            ctx.rec.error(format!(
                "agent {} iteration {}: {e}",
                self.idx, self.iteration
            ));
        }
    }

    async fn mixed_step(&mut self) -> Result<(), HammerError> {
        let cfg = Arc::clone(&self.ctx.cfg);
        self.fast_ops().await?;
        if self.rng.percent(cfg.poison_pct) {
            self.poison_cycle().await?;
        } else {
            let conflict = self.rng.percent(cfg.conflict_pct);
            self.commit_cycle(conflict).await?;
        }
        if cfg.test_cmd.is_some() && self.iteration.is_multiple_of(TEST_EVERY) {
            self.run_tests_op().await?;
        }
        Ok(())
    }

    async fn restart_step(&mut self) -> Result<(), HammerError> {
        self.fast_ops().await?;
        self.commit_cycle(false).await
    }

    /// Fast AST lane: `list_containers`, `read_symbols` and `grep_graph` on the branch.
    async fn fast_ops(&mut self) -> Result<(), HammerError> {
        let ctx = Arc::clone(&self.ctx);
        let (rec, branch) = (&ctx.rec, ctx.cfg.branch.as_str());
        let plain = CallOpts::default();
        let list = json!({ "ref": branch, "prefix": ctx.cfg.scratch_dir });
        self.conn
            .call(rec, Lane::FastAst, "list_containers", &list, plain)
            .await?;
        let mut ops = 2;
        let ids: Vec<&String> = self.symbol_id.iter().chain(ctx.shared.iter()).collect();
        if !ids.is_empty() {
            let read = json!({ "symbol_ids": ids, "ref": branch });
            self.conn
                .call(rec, Lane::FastAst, "read_symbols", &read, plain)
                .await?;
            ops += 1;
        }
        let grep = json!({ "pattern": SHARED_SYMBOL, "ref": branch, "limit": 10 });
        self.conn
            .call(rec, Lane::FastAst, "grep_graph", &grep, plain)
            .await?;
        Recorder::add(&rec.c.fast_ops, ops);
        Ok(())
    }

    /// `begin_tx` on the branch, registering the tx with the aliasing detector.
    async fn begin(&mut self) -> Result<u64, HammerError> {
        let ctx = Arc::clone(&self.ctx);
        let rec = &ctx.rec;
        let args = json!({ "ref": ctx.cfg.branch });
        let out = self
            .conn
            .call(rec, Lane::Compile, "begin_tx", &args, CallOpts::default())
            .await?;
        let tx = out
            .result()
            .get("tx_id")
            .and_then(Value::as_u64)
            .filter(|_| out.ok)
            .ok_or_else(|| {
                HammerError::Protocol(format!("begin_tx failed: {}", short(&out.envelope)))
            })?;
        if let Some(other) = rec.claim_tx(tx, self.idx) {
            rec.violation(
                &rec.c.tx_aliasing_violations,
                format!(
                    "begin_tx handed tx {tx} to agent {} while agent {other} still holds it",
                    self.idx
                ),
            );
        }
        Ok(tx)
    }

    /// Abort `tx` when still `open` and release it from the aliasing detector.
    async fn finish_tx(&mut self, tx: u64, open: bool) {
        let ctx = Arc::clone(&self.ctx);
        if open {
            let args = json!({ "tx_id": tx });
            let _aborted = self
                .conn
                .call(&ctx.rec, Lane::Compile, "abort", &args, CallOpts::default())
                .await;
        }
        ctx.rec.release_tx(tx, self.idx);
    }

    /// Aliasing check: no other agent's symbol may appear in a view of this agent's tx.
    fn check_foreign(&self, view: &Value, tool: &str, tx: u64) {
        if let Some(other) = foreign_agent(&view.to_string(), self.idx) {
            let rec = &self.ctx.rec;
            rec.violation(
                &rec.c.tx_aliasing_violations,
                format!(
                    "{tool} of agent {}'s tx {tx} shows agent {other}'s symbol",
                    self.idx
                ),
            );
        }
    }

    fn check_preview(&self, tx: u64, preview: &ToolOutcome) {
        if let Some(reported) = preview.result().get("tx_id").and_then(Value::as_u64)
            && reported != tx
        {
            let rec = &self.ctx.rec;
            rec.violation(
                &rec.c.tx_aliasing_violations,
                format!(
                    "preview_tx of agent {}'s tx {tx} described tx {reported}",
                    self.idx
                ),
            );
        }
        self.check_foreign(&preview.envelope, "preview_tx", tx);
    }

    fn idempotency_key(&self, kind: &str) -> String {
        format!(
            "hammer-{}-{kind}-a{}-i{}",
            self.ctx.run_id, self.idx, self.iteration
        )
    }

    /// `commit` under `key`: `(ok, envelope)`; an HTTP refusal is a failed commit, not an error.
    async fn commit(
        &mut self,
        args: &Value,
        key: &str,
        stream: bool,
    ) -> Result<(bool, Value), HammerError> {
        let ctx = Arc::clone(&self.ctx);
        let opts = CallOpts {
            idempotency_key: Some(key),
            stream,
        };
        match self
            .conn
            .call(&ctx.rec, Lane::Compile, "commit", args, opts)
            .await
        {
            Ok(out) => Ok((out.ok, out.envelope)),
            Err(HammerError::Http { status, body, .. }) => Ok((
                false,
                json!({ "ok": false, "http_status": status, "error": body }),
            )),
            Err(e) => Err(e),
        }
    }

    /// A valid edit (plus the shared symbol when `conflict`) staged, previewed and committed.
    async fn commit_cycle(&mut self, conflict: bool) -> Result<(), HammerError> {
        let tx = self.begin().await?;
        let landed = self.commit_in_tx(tx, conflict).await;
        self.finish_tx(tx, !matches!(landed, Ok(true))).await;
        landed.map(|_| ())
    }

    async fn commit_in_tx(&mut self, tx: u64, conflict: bool) -> Result<bool, HammerError> {
        let ctx = Arc::clone(&self.ctx);
        let rec = &ctx.rec;
        let value = self.iteration.wrapping_add(1);
        let body = agent_body(&self.name, value);
        let mut lines = line_count(&body);
        let creating = self.symbol_id.is_none();
        let mut ops = Vec::new();
        if let Some(id) = &self.symbol_id {
            ops.push(json!({ "op": "write_symbol", "symbol_id": id, "body": body }));
        } else {
            ops.push(json!({ "op": "create_container", "path": self.path, "language": "python" }));
            ops.push(json!({ "op": "create_symbol", "path": self.path, "body": body }));
        }
        if conflict && let Some(shared) = &ctx.shared {
            let shared_body = shared_symbol_body(self.idx, value);
            lines += line_count(&shared_body);
            ops.push(json!({ "op": "write_symbol", "symbol_id": shared, "body": shared_body }));
        }
        let plain = CallOpts::default();
        let stage = json!({ "tx_id": tx, "ops": ops });
        let staged = self
            .conn
            .call(rec, Lane::Compile, "stage_batch", &stage, plain)
            .await?;
        if !staged.ok {
            Recorder::bump(&rec.c.stage_rejected);
            rec.error(format!(
                "agent {}: valid stage_batch refused: {}",
                self.idx,
                short(&staged.envelope)
            ));
            if creating {
                // Another run (or a lost reply) may have created the file already.
                self.symbol_id =
                    resolve_symbol(&mut self.conn, rec, &ctx.cfg.branch, &self.path, &self.name)
                        .await?;
            }
            return Ok(false);
        }
        let tx_args = json!({ "tx_id": tx });
        let preview = self
            .conn
            .call(rec, Lane::Compile, "preview_tx", &tx_args, plain)
            .await?;
        self.check_preview(tx, &preview);
        if self.iteration.is_multiple_of(DIFF_EVERY) {
            let diff = self
                .conn
                .call(rec, Lane::Compile, "diff_tx", &tx_args, plain)
                .await?;
            self.check_foreign(&diff.envelope, "diff_tx", tx);
        }
        let message = format!(
            "sace-hammer {}: agent {} iteration {}",
            ctx.run_id, self.idx, self.iteration
        );
        let args = json!({ "tx_id": tx, "message": message });
        let key = self.idempotency_key("c");
        let stream = self.iteration.is_multiple_of(2);
        Recorder::bump(&rec.c.commits_attempted);
        let (ok, envelope) = self.commit(&args, &key, stream).await?;
        if ok {
            self.on_landed(lines, creating, &args, &key, &envelope)
                .await?;
            return Ok(true);
        }
        if !is_conflict(&envelope) {
            Recorder::bump(&rec.c.commits_rejected);
            rec.error(format!(
                "agent {}: valid commit refused: {}",
                self.idx,
                short(&envelope)
            ));
            return Ok(false);
        }
        Recorder::bump(&rec.c.conflicts);
        let rebased = self
            .conn
            .call(rec, Lane::Compile, "rebase_tx", &tx_args, plain)
            .await?;
        if !rebased.ok {
            Recorder::bump(&rec.c.commits_rejected);
            return Ok(false);
        }
        let retry_key = self.idempotency_key("r");
        let (ok, envelope) = self.commit(&args, &retry_key, false).await?;
        if ok {
            Recorder::bump(&rec.c.conflicts_recovered);
            self.on_landed(lines, creating, &args, &retry_key, &envelope)
                .await?;
            return Ok(true);
        }
        Recorder::bump(&rec.c.commits_rejected);
        Ok(false)
    }

    /// Bookkeeping of a landed valid commit, plus the periodic idempotent replay.
    async fn on_landed(
        &mut self,
        lines: u64,
        created: bool,
        args: &Value,
        key: &str,
        envelope: &Value,
    ) -> Result<(), HammerError> {
        let ctx = Arc::clone(&self.ctx);
        let rec = &ctx.rec;
        Recorder::bump(&rec.c.commits_landed);
        Recorder::add(&rec.c.lines_committed, lines);
        self.landed += 1;
        let original = envelope
            .pointer("/result/commit_id")
            .cloned()
            .unwrap_or(Value::Null);
        if ctx.cfg.replay_every > 0 && self.landed.is_multiple_of(ctx.cfg.replay_every) {
            self.replay(args, key, &original).await;
        }
        if created {
            self.symbol_id =
                resolve_symbol(&mut self.conn, rec, &ctx.cfg.branch, &self.path, &self.name)
                    .await?;
        }
        Ok(())
    }

    /// Re-send a landed `commit` with its `Idempotency-Key`: it must replay the recorded reply,
    /// never commit again.
    async fn replay(&mut self, args: &Value, key: &str, original: &Value) {
        let ctx = Arc::clone(&self.ctx);
        let rec = &ctx.rec;
        Recorder::bump(&rec.c.idempotency_replays);
        let opts = CallOpts {
            idempotency_key: Some(key),
            stream: false,
        };
        match self
            .conn
            .call(rec, Lane::Compile, "commit", args, opts)
            .await
        {
            Ok(out) if out.ok => {
                let replayed = out
                    .result()
                    .get("commit_id")
                    .cloned()
                    .unwrap_or(Value::Null);
                if replayed != *original {
                    rec.violation(
                        &rec.c.idempotency_violations,
                        format!(
                            "agent {}: replaying Idempotency-Key {key} committed again ({replayed} != original {original})",
                            self.idx
                        ),
                    );
                }
            }
            Ok(_) | Err(_) => Recorder::bump(&rec.c.idempotency_replay_errors),
        }
    }

    /// A deliberately broken edit of this agent's symbol (or the shared one): it must never land.
    async fn poison_cycle(&mut self) -> Result<(), HammerError> {
        let ctx = Arc::clone(&self.ctx);
        let target = match (&self.symbol_id, &ctx.shared) {
            (Some(own), _) => (own.clone(), self.name.clone()),
            (None, Some(shared)) => (shared.clone(), SHARED_SYMBOL.to_string()),
            (None, None) => return self.commit_cycle(false).await,
        };
        Recorder::bump(&ctx.rec.c.poison_attempts);
        let tx = self.begin().await?;
        let landed = self.poison_in_tx(tx, &target.0, &target.1).await;
        self.finish_tx(tx, !matches!(landed, Ok(true))).await;
        landed.map(|_| ())
    }

    async fn poison_in_tx(
        &mut self,
        tx: u64,
        target: &str,
        name: &str,
    ) -> Result<bool, HammerError> {
        let ctx = Arc::clone(&self.ctx);
        let rec = &ctx.rec;
        let plain = CallOpts::default();
        let body = poison_body(name, self.rng.next_u64());
        let stage = json!({ "tx_id": tx, "ops": [{ "op": "write_symbol", "symbol_id": target, "body": body }] });
        match self
            .conn
            .call(rec, Lane::Compile, "stage_batch", &stage, plain)
            .await
        {
            Ok(out) if out.ok => {}
            Ok(_) | Err(HammerError::Http { .. }) => {
                Recorder::bump(&rec.c.poison_rejected);
                return Ok(false);
            }
            Err(e) => return Err(e),
        }
        self.conn
            .call(
                rec,
                Lane::Compile,
                "preview_tx",
                &json!({ "tx_id": tx }),
                plain,
            )
            .await?;
        let message = format!(
            "sace-hammer {}: POISON agent {} iteration {}",
            ctx.run_id, self.idx, self.iteration
        );
        let args = json!({ "tx_id": tx, "message": message });
        let key = self.idempotency_key("p");
        let (ok, envelope) = self.commit(&args, &key, false).await?;
        if ok {
            rec.violation(
                &rec.c.poison_commit_accepted,
                format!(
                    "agent {}: broken body of `{name}` was committed: {}",
                    self.idx,
                    short(&envelope)
                ),
            );
            return Ok(true);
        }
        Recorder::bump(&rec.c.poison_rejected);
        Ok(false)
    }

    /// `run_tests` of `--test-cmd` on the branch (delta projection, streamed).
    async fn run_tests_op(&mut self) -> Result<(), HammerError> {
        let ctx = Arc::clone(&self.ctx);
        let Some((command, args)) = ctx.cfg.test_cmd.as_ref().and_then(|cmd| cmd.split_first())
        else {
            return Ok(());
        };
        let rec = &ctx.rec;
        let run = json!({ "command": command, "args": args, "ref": ctx.cfg.branch, "projection": "delta" });
        let opts = CallOpts {
            idempotency_key: None,
            stream: true,
        };
        let out = self
            .conn
            .call(rec, Lane::Test, "run_tests", &run, opts)
            .await?;
        Recorder::bump(&rec.c.tests_run);
        let passed = out.ok
            && out
                .result()
                .get("passed")
                .and_then(Value::as_bool)
                .unwrap_or(true);
        if !passed {
            Recorder::bump(&rec.c.tests_failed);
        }
        Ok(())
    }
}

/// Drive one virtual agent until its iterations or the run deadline are exhausted.
async fn run_agent(ctx: Arc<RunCtx>, idx: usize) {
    let mut agent = Agent::new(Arc::clone(&ctx), idx);
    if let Err(e) = agent.start().await {
        Recorder::bump(&ctx.rec.c.agents_failed);
        push_capped(&ctx.rec.errors, format!("agent {idx} failed to start: {e}"));
        return;
    }
    while !agent.done() {
        agent.step().await;
        agent.iteration += 1;
    }
    agent.conn.close(&ctx.rec).await;
}

/// The live symbol id of `name` in container `path` on `branch` (`None` when either is missing).
async fn resolve_symbol(
    conn: &mut McpConn,
    rec: &Recorder,
    branch: &str,
    path: &str,
    name: &str,
) -> Result<Option<String>, HammerError> {
    let args = json!({ "path": path, "ref": branch });
    let out = match conn
        .call(
            rec,
            Lane::FastAst,
            "read_container",
            &args,
            CallOpts::default(),
        )
        .await
    {
        Ok(out) if out.ok => out,
        Ok(_) | Err(HammerError::Http { .. }) => return Ok(None),
        Err(e) => return Err(e),
    };
    Ok(out
        .result()
        .get("outline")
        .and_then(Value::as_array)
        .and_then(|outline| {
            outline
                .iter()
                .find(|member| member.get("name").and_then(Value::as_str) == Some(name))
        })
        .and_then(|member| member.get("symbol_id"))
        .and_then(Value::as_str)
        .map(str::to_string))
}

/// Prepare the run: optionally fork the scratch branch, then find (or seed) the shared symbol.
async fn setup(
    cfg: &HammerConfig,
    transport: &Arc<Transport>,
    rec: &Recorder,
) -> Result<Option<String>, HammerError> {
    let token = cfg
        .tokens
        .first()
        .cloned()
        .ok_or_else(|| HammerError::Protocol("no bearer token".to_string()))?;
    let mut conn = McpConn::new(Arc::clone(transport), token);
    conn.ensure_session(rec).await?;
    let shared = setup_with(&mut conn, cfg, rec).await;
    conn.close(rec).await;
    shared
}

async fn setup_with(
    conn: &mut McpConn,
    cfg: &HammerConfig,
    rec: &Recorder,
) -> Result<Option<String>, HammerError> {
    let plain = CallOpts::default();
    if cfg.create_branch {
        create_branch(conn, cfg, rec).await?;
    }
    let shared_path = format!("{}/shared.py", cfg.scratch_dir);
    if let Some(id) = resolve_symbol(conn, rec, &cfg.branch, &shared_path, SHARED_SYMBOL).await? {
        return Ok(Some(id));
    }
    if !cfg.mode.commits() {
        return Ok(None);
    }
    let begun = conn
        .call(
            rec,
            Lane::Compile,
            "begin_tx",
            &json!({ "ref": cfg.branch }),
            plain,
        )
        .await?;
    let tx = begun
        .result()
        .get("tx_id")
        .and_then(Value::as_u64)
        .filter(|_| begun.ok)
        .ok_or_else(|| {
            HammerError::Protocol(format!("setup begin_tx failed: {}", short(&begun.envelope)))
        })?;
    let ops = json!([
        { "op": "create_container", "path": shared_path, "language": "python" },
        { "op": "create_symbol", "path": shared_path, "body": shared_symbol_body(0, 0) },
    ]);
    let staged = conn
        .call(
            rec,
            Lane::Compile,
            "stage_batch",
            &json!({ "tx_id": tx, "ops": ops }),
            plain,
        )
        .await?;
    let committed = if staged.ok {
        let commit =
            json!({ "tx_id": tx, "message": "sace-hammer: seed the shared conflict symbol" });
        conn.call(rec, Lane::Compile, "commit", &commit, plain)
            .await?
    } else {
        staged
    };
    if !committed.ok {
        let _aborted = conn
            .call(rec, Lane::Compile, "abort", &json!({ "tx_id": tx }), plain)
            .await;
        return Err(HammerError::Protocol(format!(
            "seeding {shared_path} failed: {}",
            short(&committed.envelope)
        )));
    }
    resolve_symbol(conn, rec, &cfg.branch, &shared_path, SHARED_SYMBOL).await
}

/// Fork `cfg.branch` from `cfg.base_ref`; an already existing branch is reused.
async fn create_branch(
    conn: &mut McpConn,
    cfg: &HammerConfig,
    rec: &Recorder,
) -> Result<(), HammerError> {
    let args = json!({ "name": cfg.branch, "from_ref": cfg.base_ref });
    let refusal = match conn
        .call(
            rec,
            Lane::FastAst,
            "create_branch",
            &args,
            CallOpts::default(),
        )
        .await
    {
        Ok(out) if out.ok => return Ok(()),
        Ok(out) => out.envelope.to_string(),
        Err(HammerError::Http { body, .. }) => body,
        Err(e) => return Err(e),
    };
    if refusal.to_ascii_lowercase().contains("exist") {
        return Ok(());
    }
    Err(HammerError::Protocol(format!(
        "create_branch `{}` from `{}` failed: {}",
        cfg.branch,
        cfg.base_ref,
        truncate(&refusal, 400)
    )))
}

/// `hammer_aNNNN`: agent `idx`'s function name.
fn agent_symbol_name(idx: usize) -> String {
    format!("{AGENT_PREFIX}{idx:04}")
}

/// A valid body of agent function `name`.
fn agent_body(name: &str, value: u64) -> String {
    format!("def {name}():\n    return {value}\n")
}

/// A valid body of the shared conflict symbol, as last written by agent `idx`.
fn shared_symbol_body(idx: usize, value: u64) -> String {
    format!("def {SHARED_SYMBOL}():\n    return {value}  # last writer: agent {idx}\n")
}

/// A deliberately broken Python body for `name` (unbalanced paren, missing colon or a
/// mis-indented body), chosen by `roll`.
fn poison_body(name: &str, roll: u64) -> String {
    match roll % 3 {
        0 => format!("def {name}(:\n    return 1\n"),
        1 => format!("def {name}()\n    return 1\n"),
        _ => format!("def {name}():\nreturn 1\n"),
    }
}

fn line_count(body: &str) -> u64 {
    u64::try_from(body.lines().count()).unwrap_or(u64::MAX)
}

/// The first agent other than `own` whose `hammer_aNNNN` symbol name appears in `text`.
fn foreign_agent(text: &str, own: usize) -> Option<usize> {
    let mut rest = text;
    while let Some(at) = rest.find(AGENT_PREFIX) {
        let after = rest.get(at + AGENT_PREFIX.len()..)?;
        let digits: String = after.chars().take_while(char::is_ascii_digit).collect();
        if digits.len() >= 4
            && let Ok(agent) = digits.parse::<usize>()
            && agent != own
        {
            return Some(agent);
        }
        rest = after;
    }
    None
}

/// Whether a refused commit was a concurrency conflict (`rebase_tx` and retry).
fn is_conflict(envelope: &Value) -> bool {
    let text = envelope.to_string().to_ascii_lowercase();
    text.contains("conflict") || text.contains("rebase") || text.contains("stale")
}

/// A per-run id making every `Idempotency-Key` unique across runs.
#[expect(
    clippy::disallowed_methods,
    reason = "a client-side load harness salts its run id with the wall clock, never replayed"
)]
fn new_run_id(seed: u64) -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let mixed = now.as_secs().rotate_left(20)
        ^ u64::from(now.subsec_nanos())
        ^ u64::from(std::process::id()).rotate_left(40)
        ^ seed;
    format!("{mixed:x}")
}

/// Run one hammer: set up the scratch branch and shared symbol, drive `agents` concurrent
/// virtual agents until the deadline / iteration budget, then report. Never panics: a setup
/// failure is reported in [`HammerReport::setup_error`] (and fails the verdict).
#[expect(
    clippy::disallowed_methods,
    reason = "benchmark run timing and deadline of a client-side load harness, never replayed"
)]
pub async fn run_hammer(config: HammerConfig) -> HammerReport {
    let started = Instant::now();
    let rec = Arc::new(Recorder::default());
    let run_id = new_run_id(config.seed);
    let transport = match Transport::new(&config) {
        Ok(transport) => Arc::new(transport),
        Err(e) => {
            return HammerReport::from_run(&config, &run_id, &rec, started.elapsed(), Some(e));
        }
    };
    let shared = match setup(&config, &transport, &rec).await {
        Ok(shared) => shared,
        Err(e) => {
            let error = Some(format!("setup failed: {e}"));
            return HammerReport::from_run(&config, &run_id, &rec, started.elapsed(), error);
        }
    };
    let deadline = if config.duration.is_zero() {
        None
    } else {
        Instant::now().checked_add(config.duration)
    };
    let grace = config.request_timeout.saturating_add(GRACE);
    let cfg = Arc::new(config);
    let ctx = Arc::new(RunCtx {
        cfg: Arc::clone(&cfg),
        rec: Arc::clone(&rec),
        transport,
        shared,
        run_id: run_id.clone(),
        deadline,
        connect_gate: Semaphore::new(CONNECT_CONCURRENCY),
    });
    let mut agents = JoinSet::new();
    for idx in 0..cfg.agents {
        agents.spawn(run_agent(Arc::clone(&ctx), idx));
    }
    let hard_stop = deadline.and_then(|deadline| deadline.checked_add(grace));
    loop {
        let next = match hard_stop {
            Some(stop) => {
                let stop = tokio::time::Instant::from_std(stop);
                if let Ok(next) = tokio::time::timeout_at(stop, agents.join_next()).await {
                    next
                } else {
                    rec.error(format!(
                        "{} agents still busy {}s past the deadline were aborted",
                        agents.len(),
                        grace.as_secs()
                    ));
                    agents.abort_all();
                    break;
                }
            }
            None => agents.join_next().await,
        };
        match next {
            Some(Ok(())) => {}
            Some(Err(e)) => {
                Recorder::bump(&rec.c.agents_failed);
                push_capped(&rec.errors, format!("agent task failed: {e}"));
            }
            None => break,
        }
    }
    HammerReport::from_run(&cfg, &run_id, &rec, started.elapsed(), None)
}

/// Outcome of one hammer run: invariant checkers, throughput, latency and HTTP statistics.
#[derive(Debug, Clone)]
pub struct HammerReport {
    pub run_id: String,
    pub mode: HammerMode,
    pub agents: usize,
    pub branch: String,
    pub elapsed: Duration,
    /// Set when the run could not start (bad endpoint, unreachable server, refused setup).
    pub setup_error: Option<String>,
    // Invariants: every one of these must stay 0.
    /// A `tx_id` handed to two live agents, or another agent's symbol in a `preview_tx` /
    /// `diff_tx` of this agent's tx.
    pub tx_aliasing_violations: u64,
    /// A deliberately broken edit that committed.
    pub poison_commit_accepted: u64,
    /// An `Idempotency-Key` replay that committed again.
    pub idempotency_violations: u64,
    /// `Broken pipe` / `adapter write error` answers.
    pub broken_pipe_errors: u64,
    // Restart tracking.
    pub sessions_initialized: u64,
    pub sessions_survived_restart: u64,
    pub sessions_lost_on_restart: u64,
    pub transport_errors: u64,
    // Throughput.
    pub requests: u64,
    pub fast_ops: u64,
    pub commits_attempted: u64,
    pub commits_landed: u64,
    pub commits_rejected: u64,
    pub conflicts: u64,
    pub conflicts_recovered: u64,
    pub stage_rejected: u64,
    pub poison_attempts: u64,
    pub poison_rejected: u64,
    pub idempotency_replays: u64,
    pub idempotency_replay_errors: u64,
    pub tests_run: u64,
    pub tests_failed: u64,
    pub rate_limited: u64,
    pub agents_failed: u64,
    pub cycle_errors: u64,
    pub lines_committed: u64,
    /// Latency per lane (`fast_ast`, `compile`, `test`).
    pub lanes: BTreeMap<String, LaneStats>,
    /// Answers per HTTP status (plus `transport_error` / `timeout`).
    pub http_status: BTreeMap<String, u64>,
    /// Messages of the first invariant violations.
    pub violations: Vec<String>,
    /// Messages of the first failed iterations (not violations).
    pub error_samples: Vec<String>,
}

impl HammerReport {
    fn from_run(
        cfg: &HammerConfig,
        run_id: &str,
        rec: &Recorder,
        elapsed: Duration,
        setup_error: Option<String>,
    ) -> Self {
        let c = &rec.c;
        let get = |counter: &AtomicU64| counter.load(Ordering::Relaxed);
        let lanes = lock(&rec.lanes)
            .iter()
            .map(|(lane, samples)| (lane.name().to_string(), samples.stats()))
            .collect();
        Self {
            run_id: run_id.to_string(),
            mode: cfg.mode,
            agents: cfg.agents,
            branch: cfg.branch.clone(),
            elapsed,
            setup_error,
            tx_aliasing_violations: get(&c.tx_aliasing_violations),
            poison_commit_accepted: get(&c.poison_commit_accepted),
            idempotency_violations: get(&c.idempotency_violations),
            broken_pipe_errors: get(&c.broken_pipe_errors),
            sessions_initialized: get(&c.sessions_initialized),
            sessions_survived_restart: get(&c.sessions_survived_restart),
            sessions_lost_on_restart: get(&c.sessions_lost_on_restart),
            transport_errors: get(&c.transport_errors),
            requests: get(&c.requests),
            fast_ops: get(&c.fast_ops),
            commits_attempted: get(&c.commits_attempted),
            commits_landed: get(&c.commits_landed),
            commits_rejected: get(&c.commits_rejected),
            conflicts: get(&c.conflicts),
            conflicts_recovered: get(&c.conflicts_recovered),
            stage_rejected: get(&c.stage_rejected),
            poison_attempts: get(&c.poison_attempts),
            poison_rejected: get(&c.poison_rejected),
            idempotency_replays: get(&c.idempotency_replays),
            idempotency_replay_errors: get(&c.idempotency_replay_errors),
            tests_run: get(&c.tests_run),
            tests_failed: get(&c.tests_failed),
            rate_limited: get(&c.rate_limited),
            agents_failed: get(&c.agents_failed),
            cycle_errors: get(&c.cycle_errors),
            lines_committed: get(&c.lines_committed),
            lanes,
            http_status: lock(&rec.http_status).clone(),
            violations: lock(&rec.violations).clone(),
            error_samples: lock(&rec.errors).clone(),
        }
    }

    /// Sum of every invariant counter (must be 0).
    pub fn invariant_violations(&self) -> u64 {
        self.tx_aliasing_violations
            .saturating_add(self.poison_commit_accepted)
            .saturating_add(self.idempotency_violations)
            .saturating_add(self.broken_pipe_errors)
    }

    /// `PASS`: setup succeeded, every agent started, no invariant was violated and the mode's
    /// workload actually ran (commits landed, reads or tests ran, poison was attempted).
    pub fn passed(&self) -> bool {
        let workload_ran = match self.mode {
            HammerMode::Mixed | HammerMode::CommitStorm | HammerMode::RestartCheck => {
                self.commits_landed > 0
            }
            HammerMode::FastOnly => self.fast_ops > 0,
            HammerMode::TestStorm => self.tests_run > 0,
            HammerMode::PoisonCommits => self.poison_attempts > 0,
        };
        self.setup_error.is_none()
            && self.agents_failed == 0
            && self.invariant_violations() == 0
            && workload_ran
    }

    pub fn verdict(&self) -> &'static str {
        if self.passed() { "PASS" } else { "FAIL" }
    }

    pub fn commits_per_minute(&self) -> f64 {
        per_second(self.commits_landed, self.elapsed) * 60.0
    }

    /// Committed body lines extrapolated to one hour.
    pub fn estimated_lines_per_hour(&self) -> f64 {
        per_second(self.lines_committed, self.elapsed) * 3600.0
    }

    /// The `--json` report.
    pub fn to_json(&self) -> Value {
        let lanes: Map<String, Value> = self
            .lanes
            .iter()
            .map(|(name, s)| {
                let stats = json!({ "count": s.count, "p50_ms": s.p50_ms, "p95_ms": s.p95_ms,
                                    "p99_ms": s.p99_ms, "max_ms": s.max_ms });
                (name.clone(), stats)
            })
            .collect();
        let invariants = json!({
            "tx_aliasing_violations": self.tx_aliasing_violations,
            "poison_commit_accepted": self.poison_commit_accepted,
            "idempotency_violations": self.idempotency_violations,
            "broken_pipe_errors": self.broken_pipe_errors,
        });
        let restart = json!({
            "sessions_initialized": self.sessions_initialized,
            "sessions_survived_restart": self.sessions_survived_restart,
            "sessions_lost_on_restart": self.sessions_lost_on_restart,
            "transport_errors": self.transport_errors,
        });
        let mut throughput = Map::new();
        for (name, value) in self.throughput_rows() {
            throughput.insert(name.to_string(), json!(value));
        }
        throughput.insert(
            "commits_per_minute".to_string(),
            json!(self.commits_per_minute()),
        );
        throughput.insert(
            "estimated_lines_per_hour".to_string(),
            json!(self.estimated_lines_per_hour()),
        );
        json!({
            "verdict": self.verdict(),
            "run_id": self.run_id,
            "mode": self.mode.as_str(),
            "agents": self.agents,
            "branch": self.branch,
            "elapsed_secs": self.elapsed.as_secs_f64(),
            "setup_error": self.setup_error,
            "invariants": invariants,
            "restart": restart,
            "throughput": throughput,
            "latency_ms": lanes,
            "http_status": self.http_status,
            "violations": self.violations,
            "error_samples": self.error_samples,
        })
    }

    fn throughput_rows(&self) -> [(&'static str, u64); 19] {
        [
            ("requests", self.requests),
            ("fast_ops", self.fast_ops),
            ("commits_attempted", self.commits_attempted),
            ("commits_landed", self.commits_landed),
            ("commits_rejected", self.commits_rejected),
            ("conflicts", self.conflicts),
            ("conflicts_recovered", self.conflicts_recovered),
            ("stage_rejected", self.stage_rejected),
            ("poison_attempts", self.poison_attempts),
            ("poison_rejected", self.poison_rejected),
            ("idempotency_replays", self.idempotency_replays),
            ("idempotency_replay_errors", self.idempotency_replay_errors),
            ("tests_run", self.tests_run),
            ("tests_failed", self.tests_failed),
            ("rate_limited", self.rate_limited),
            ("agents_failed", self.agents_failed),
            ("cycle_errors", self.cycle_errors),
            ("lines_committed", self.lines_committed),
            ("transport_errors", self.transport_errors),
        ]
    }

    /// The human scorecard.
    pub fn render_scorecard(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(
            out,
            "sace-hammer run {} | mode {} | {} agents | branch {} | {:.1}s",
            self.run_id,
            self.mode.as_str(),
            self.agents,
            self.branch,
            self.elapsed.as_secs_f64()
        );
        let _ = writeln!(out, "VERDICT: {}", self.verdict());
        if let Some(error) = &self.setup_error {
            let _ = writeln!(out, "setup error: {error}");
        }
        let _ = writeln!(out, "\ninvariants (all must be 0)");
        let invariants = [
            ("tx_aliasing_violations", self.tx_aliasing_violations),
            ("poison_commit_accepted", self.poison_commit_accepted),
            ("idempotency_violations", self.idempotency_violations),
            ("broken_pipe_errors", self.broken_pipe_errors),
        ];
        for (name, value) in invariants {
            let _ = writeln!(out, "  {name:<28}{value:>12}");
        }
        let _ = writeln!(out, "\nrestart tracking");
        let restart = [
            ("sessions_initialized", self.sessions_initialized),
            ("sessions_survived_restart", self.sessions_survived_restart),
            ("sessions_lost_on_restart", self.sessions_lost_on_restart),
        ];
        for (name, value) in restart {
            let _ = writeln!(out, "  {name:<28}{value:>12}");
        }
        let _ = writeln!(out, "\nthroughput");
        for (name, value) in self.throughput_rows() {
            let _ = writeln!(out, "  {name:<28}{value:>12}");
        }
        let _ = writeln!(
            out,
            "  {:<28}{:>12.1}",
            "commits_per_minute",
            self.commits_per_minute()
        );
        let _ = writeln!(
            out,
            "  {:<28}{:>12.0}",
            "estimated_lines_per_hour",
            self.estimated_lines_per_hour()
        );
        let _ = writeln!(
            out,
            "\nlatency (ms)   {:>10} {:>10} {:>10} {:>10} {:>10}",
            "count", "p50", "p95", "p99", "max"
        );
        for (name, s) in &self.lanes {
            let _ = writeln!(
                out,
                "  {name:<12} {:>10} {:>10.1} {:>10.1} {:>10.1} {:>10.1}",
                s.count, s.p50_ms, s.p95_ms, s.p99_ms, s.max_ms
            );
        }
        let statuses: Vec<String> = self
            .http_status
            .iter()
            .map(|(status, n)| format!("{status}={n}"))
            .collect();
        let _ = writeln!(out, "\nhttp status: {}", statuses.join(" "));
        for violation in &self.violations {
            let _ = writeln!(out, "VIOLATION: {violation}");
        }
        for error in &self.error_samples {
            let _ = writeln!(out, "error: {error}");
        }
        out
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "test assertions"
)]
mod tests {
    use super::{
        Endpoint, HammerConfig, HammerMode, foreign_agent, parse_args, percentile, poison_body,
        run_hammer, sse_messages,
    };
    use crate::{AppState, ServerConfig, auth, build_router, metrics, registry};
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Duration;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn hammer_parse_args_reads_every_flag_and_falls_back_to_the_env_token() {
        let cfg = parse_args(
            args(&[
                "--url",
                "https://sace.example:8443",
                "--repo",
                "sace",
                "--agents=2000",
                "--duration-secs",
                "90",
                "--branch",
                "bench/x",
                "--create-branch",
                "--base-ref",
                "origin-main",
                "--mode",
                "commit-storm",
                "--poison-pct",
                "20",
                "--conflict-pct=5",
                "--test-cmd",
                "cargo test -p sace-model",
                "--json",
            ]),
            Some("t1, t2,".to_string()),
        )
        .unwrap();
        assert_eq!(cfg.tokens, ["t1", "t2"]);
        assert_eq!(cfg.agents, 2000);
        assert_eq!(cfg.duration, Duration::from_secs(90));
        assert_eq!(cfg.branch, "bench/x");
        assert!(cfg.create_branch && cfg.json);
        assert_eq!(cfg.base_ref, "origin-main");
        assert_eq!(cfg.mode, HammerMode::CommitStorm);
        assert_eq!((cfg.poison_pct, cfg.conflict_pct), (20, 5));
        assert_eq!(cfg.test_cmd.unwrap().join(" "), "cargo test -p sace-model");
        let explicit = parse_args(
            args(&["--repo", "r", "--token", "secret-cli"]),
            Some("env".to_string()),
        )
        .unwrap();
        assert_eq!(explicit.tokens, ["secret-cli"]);
        assert_eq!(explicit.branch, "hammer-bench");
        assert_eq!((explicit.poison_pct, explicit.conflict_pct), (15, 10));
        assert!(
            !format!("{explicit:?}").contains("secret-cli"),
            "tokens are redacted"
        );
    }

    #[test]
    fn hammer_parse_args_rejects_bad_input() {
        assert!(
            parse_args(args(&["--repo", "r"]), None)
                .unwrap_err()
                .contains("--token")
        );
        assert!(
            parse_args(args(&["--token", "t"]), None)
                .unwrap_err()
                .contains("--repo")
        );
        let bad: [&[&str]; 8] = [
            &["--poison-pct", "101"],
            &["--mode", "test-storm"],
            &["--mode", "chaos"],
            &["--agents", "0"],
            &["--agents", "many"],
            &["--bogus"],
            &["--url", "ftp://x"],
            &["--branch"],
        ];
        for extra in bad {
            let mut list = args(&["--repo", "r", "--token", "t"]);
            list.extend(args(extra));
            assert!(parse_args(list, None).is_err(), "{extra:?} must be refused");
        }
    }

    #[test]
    fn hammer_endpoint_parse_appends_the_repo_mcp_path() {
        let e = Endpoint::parse("https://sace.example:8443", "sace").unwrap();
        assert!(e.tls);
        assert_eq!((e.host.as_str(), e.port), ("sace.example", 8443));
        assert_eq!(e.authority, "sace.example:8443");
        assert_eq!(e.mcp_path, "/v1/repos/sace/mcp");
        let e = Endpoint::parse("http://127.0.0.1:9000/v1/repos/other/mcp/", "ignored").unwrap();
        assert!(!e.tls);
        assert_eq!(e.mcp_path, "/v1/repos/other/mcp");
        let e = Endpoint::parse("http://[::1]", "r").unwrap();
        assert_eq!((e.host.as_str(), e.port), ("::1", 80));
        assert!(Endpoint::parse("http://host:notaport", "r").is_err());
    }

    #[test]
    fn hammer_sse_poison_and_aliasing_helpers() {
        let sse = "event: message\ndata: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\"}\n\n\
                   : keepalive\n\ndata: {\"jsonrpc\":\"2.0\",\ndata: \"id\":7,\"result\":{}}\n\n";
        let messages = sse_messages(sse);
        assert_eq!(messages.len(), 2, "{messages:?}");
        assert_eq!(messages[1]["id"], 7);
        assert_eq!(
            foreign_agent("sym_hammer_agent_0003_py__hammer_a0003", 3),
            None
        );
        assert_eq!(foreign_agent("hammer_a0003 then hammer_a0012", 3), Some(12));
        assert_eq!(foreign_agent("hammer_shared hammer_a12", 3), None);
        for roll in 0..3 {
            let body = poison_body("hammer_a0001", roll);
            assert!(body.starts_with("def hammer_a0001"), "{body}");
        }
        let sorted: Vec<u64> = (1..=100).collect();
        assert_eq!((percentile(&sorted, 50), percentile(&sorted, 99)), (50, 99));
        assert_eq!(percentile(&[], 50), 0);
    }

    /// The repo's real Python adapter sidecar (`adapters/py`).
    fn python_adapters() -> Vec<(String, Vec<String>)> {
        let script =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../adapters/py/sace_adapter_py.py");
        vec![(
            "python".to_string(),
            vec![
                if cfg!(windows) { "python" } else { "python3" }.to_string(),
                "-B".to_string(),
                script.display().to_string(),
            ],
        )]
    }

    fn scratch_dir() -> PathBuf {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("sace-hammer-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    /// A real in-process `sace-server` (registry + Python adapter + full router) on an ephemeral
    /// port, hammered over real HTTP by 16 virtual agents in `mixed` mode (valid edits, poison
    /// edits, shared-symbol conflicts, idempotent replays), then re-read by a read-only swarm.
    #[tokio::test(flavor = "multi_thread", worker_threads = 8)]
    async fn hammer_sixteen_agents_mixed_mode_pass_against_a_real_in_process_server() {
        let dir = scratch_dir();
        let root = dir.join("src").join("hammer");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("app.py"), "def seed():\n    return 1\n").unwrap();
        let mut config = registry::RegistryConfig::new(dir.join("data"));
        config.compiler.max_workers = 2;
        let registry =
            registry::RepoRegistry::open(config, Arc::new(sace_mcp::SystemClock)).unwrap();
        registry
            .import_repo_with_adapters("hammer", &root, "seed", python_adapters())
            .unwrap();
        let state = AppState::new(
            ServerConfig {
                data_dir: dir.join("data"),
                ..ServerConfig::default()
            },
            Arc::new(auth::TokenStore::new()),
            Arc::new(registry),
            Arc::new(metrics::ServerMetrics::new()),
        );
        let mint = |agent: &str, role: auth::Role| {
            state
                .auth
                .mint_token(agent, role, vec!["hammer".to_string()])
                .unwrap()
                .token
        };
        let writer = mint("hammer-swarm", auth::Role::Admin);
        let reader = mint("hammer-reader", auth::Role::Read);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = build_router(state.clone());
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let report = run_hammer(HammerConfig {
            url: format!("http://{addr}"),
            repo: "hammer".to_string(),
            tokens: vec![writer],
            agents: 16,
            duration: Duration::from_mins(4),
            max_iterations: Some(3),
            create_branch: true,
            mode: HammerMode::Mixed,
            poison_pct: 25,
            conflict_pct: 25,
            replay_every: 1,
            request_timeout: Duration::from_mins(2),
            ..HammerConfig::default()
        })
        .await;
        let scorecard = report.render_scorecard();
        println!("{scorecard}");
        assert!(report.passed(), "{scorecard}");
        assert_eq!(report.invariant_violations(), 0, "{scorecard}");
        assert_eq!(report.agents_failed, 0, "{scorecard}");
        assert!(report.commits_landed >= 1, "{scorecard}");
        assert!(
            report.poison_attempts >= 1 && report.poison_rejected >= 1,
            "{scorecard}"
        );
        assert_eq!(report.poison_commit_accepted, 0, "{scorecard}");
        assert!(report.idempotency_replays >= 1, "{scorecard}");
        assert_eq!(report.idempotency_violations, 0, "{scorecard}");
        assert_eq!(report.tx_aliasing_violations, 0, "{scorecard}");
        assert!(report.fast_ops >= 16, "{scorecard}");
        assert!(report.lanes.contains_key("fast_ast") && report.lanes.contains_key("compile"));
        assert_eq!(report.to_json()["verdict"], "PASS");

        // A read-only swarm on the same branch: the shared symbol the run seeded is live.
        let readers = run_hammer(HammerConfig {
            url: format!("http://{addr}"),
            repo: "hammer".to_string(),
            tokens: vec![reader],
            agents: 4,
            duration: Duration::ZERO,
            max_iterations: Some(1),
            mode: HammerMode::FastOnly,
            ..HammerConfig::default()
        })
        .await;
        assert!(readers.passed(), "{}", readers.render_scorecard());
        assert!(readers.fast_ops >= 12, "{}", readers.render_scorecard());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
