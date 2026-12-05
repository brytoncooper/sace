//! `sace-server doctor --runtime` (issue #141): an end-to-end health check of a RUNNING server
//! that an agent can gate on before starting work. Each check yields one [`Check`] line with a
//! fix hint; the command exits non-zero when any check fails (warnings and skips do not fail).
//!
//! | check      | what it proves                                                                 |
//! |------------|--------------------------------------------------------------------------------|
//! | `server`   | `GET /healthz` + `/readyz` answer                                              |
//! | `mcp`      | a FRESH `sace-server proxy` child completes `initialize` + `list_branches`     |
//! | `token`    | the token authenticates for the repo and holds at least `--min-role`           |
//! | `git`      | `origin-main` exists, `main` contains it, and it matches the Git remote's head |
//! | `repo_root`| the host checkout is clean and at the last pulled commit (what `run_tests` sees)|
//! | `adapters` | every stdio adapter is pinned (#139), its bundle is intact and it starts       |
//! | `repo_config` | `main`'s `sace.toml` (#142) and the repo's `local.toml` are valid, no path is |
//! |            | stale, and every `requires_local` value and `sandbox.reuse` dir is present      |
//! | `path_headroom` | the longest repo path under the `run_tests` test-slot scratch prefix stays |
//! |            | under Windows' 260-char `MAX_PATH` (#282; `LongPathsEnabled` lifts it)          |
//! | `test_suites` | the suites a zero-argument `run_tests` runs (`sace.toml` `[tests.*]`, else |
//! |            | auto-detected, #298) and that each one's test runner is installed               |
//! | `run_tests`| a trivial command runs in the `run_tests` sandbox                              |
//!
//! `repo_root`, `adapters`, `repo_config`, `path_headroom` and `test_suites` read the server's `--data-dir` (the
//! doctor runs on the server host); without it they are skipped. The token role is read from `tools/list` with the `full`
//! profile, which lists exactly the tools the caller's role may call.

use crate::adapter_pin::{PinState, entry_pin_reports};
use crate::auth::Role;
use crate::proxy::{HttpMcpClient, ProxyConfig};
use crate::registry::{RepoEntry, RepoRegistry};
use serde::Serialize;
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

/// Inputs of [`run_runtime_checks`].
#[derive(Debug, Clone)]
pub struct DoctorConfig {
    /// Server origin, e.g. `http://127.0.0.1:8443`.
    pub url: String,
    pub repo: String,
    pub token: String,
    pub ca_pem: Option<PathBuf>,
    /// The server's data dir (enables the `repo_root` and `adapters` checks).
    pub data_dir: Option<PathBuf>,
    /// Lowest token role that passes the `token` check.
    pub min_role: Role,
    pub target_ref: String,
    pub tracking_ref: String,
    /// Git remote of `repo_root` compared against `tracking_ref`.
    pub remote: String,
    /// `run_tests` command (`None` skips the check); default `git --version`.
    pub test_command: Option<Vec<String>>,
    /// The `sace-server` binary spawned as the fresh proxy (normally this executable).
    pub proxy_exe: PathBuf,
    /// Upper bound of every single network or subprocess step.
    pub step_timeout: Duration,
    /// How long the `run_tests` check waits for the server's reply. Longer than `step_timeout`
    /// because the first run after a restart builds the sandbox (a copy of the repo plus its
    /// dependency links) before the command starts, which takes minutes on a large repo.
    pub run_tests_timeout: Duration,
}

/// Outcome of one check.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum CheckStatus {
    Ok,
    Warn,
    Fail,
    Skip,
}

impl CheckStatus {
    fn label(self) -> &'static str {
        match self {
            Self::Ok => "ok  ",
            Self::Warn => "warn",
            Self::Fail => "FAIL",
            Self::Skip => "skip",
        }
    }
}

/// One line of the report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Check {
    pub name: &'static str,
    pub status: CheckStatus,
    pub detail: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

impl Check {
    fn new(name: &'static str, status: CheckStatus, detail: impl Into<String>) -> Self {
        Self {
            name,
            status,
            detail: detail.into(),
            hint: None,
        }
    }

    fn hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = Some(hint.into());
        self
    }

    fn ok(name: &'static str, detail: impl Into<String>) -> Self {
        Self::new(name, CheckStatus::Ok, detail)
    }

    fn warn(name: &'static str, detail: impl Into<String>) -> Self {
        Self::new(name, CheckStatus::Warn, detail)
    }

    fn fail(name: &'static str, detail: impl Into<String>) -> Self {
        Self::new(name, CheckStatus::Fail, detail)
    }

    fn skip(name: &'static str, detail: impl Into<String>) -> Self {
        Self::new(name, CheckStatus::Skip, detail)
    }
}

/// Every check, in order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DoctorReport {
    pub repo: String,
    pub checks: Vec<Check>,
}

impl DoctorReport {
    /// `true` when no check failed (the exit-code contract).
    pub fn ok(&self) -> bool {
        self.checks.iter().all(|c| c.status != CheckStatus::Fail)
    }

    /// The `--json` document: `{ "ok", "repo", "checks": [{ name, status, detail, hint? }] }`.
    pub fn to_json(&self) -> Value {
        json!({ "ok": self.ok(), "repo": self.repo, "checks": self.checks })
    }

    /// One line per check (`ok  `, `warn`, `FAIL`, `skip`), the hint indented under it.
    pub fn render_text(&self) -> String {
        let mut lines: Vec<String> = Vec::new();
        for check in &self.checks {
            lines.push(format!(
                "{} {:<9} {}",
                check.status.label(),
                check.name,
                check.detail
            ));
            if let Some(hint) = &check.hint {
                lines.push(format!("               fix: {hint}"));
            }
        }
        let failed = self
            .checks
            .iter()
            .filter(|c| c.status == CheckStatus::Fail)
            .count();
        lines.push(if failed == 0 {
            format!("sace doctor --runtime: `{}` is healthy", self.repo)
        } else {
            format!(
                "sace doctor --runtime: {failed} check(s) failed for `{}`",
                self.repo
            )
        });
        lines.join("\n") + "\n"
    }
}

/// Run every runtime check against the server at `cfg.url`.
pub async fn run_runtime_checks(cfg: &DoctorConfig) -> DoctorReport {
    let mut checks = Vec::new();
    let http = ProxyConfig {
        endpoint_url: cfg.url.clone(),
        bearer_token: cfg.token.clone(),
        ca_pem: cfg.ca_pem.clone(),
        max_retries: 0,
    };
    let server = check_server(&http, cfg.step_timeout).await;
    let server_up = server.status == CheckStatus::Ok;
    checks.push(server);
    let entry = cfg
        .data_dir
        .as_deref()
        .map(|dir| local_entry(dir, &cfg.repo));

    if server_up {
        let mcp = run_mcp_session(cfg).await;
        checks.extend(mcp);
        let git_status = fetch_git_status(&http, cfg).await;
        let repo_root = match &entry {
            Some(Ok(entry)) => entry.repo_root.clone(),
            _ => None,
        };
        let remote_head = repo_root
            .as_deref()
            .map(|root| remote_head(root, &cfg.remote, cfg.step_timeout));
        checks.push(evaluate_git(
            &git_status,
            remote_head.as_ref(),
            &cfg.tracking_ref,
            &cfg.target_ref,
            &cfg.repo,
        ));
        checks.push(match &entry {
            None => Check::skip("repo_root", "needs --data-dir <server data dir>"),
            Some(Err(e)) => Check::fail("repo_root", e.clone())
                .hint("pass the data dir the server runs with (`serve --data-dir`)"),
            Some(Ok(entry)) => match &entry.repo_root {
                None => Check::skip("repo_root", "repo has no repo_root"),
                Some(root) => evaluate_repo_root(
                    &repo_root_state(root, cfg.step_timeout),
                    git_status
                        .as_ref()
                        .ok()
                        .and_then(|s| s.get("last_synced_git_sha"))
                        .and_then(Value::as_str),
                    &cfg.repo,
                ),
            },
        });
    } else {
        for name in ["mcp", "token", "git", "repo_root", "run_tests"] {
            checks.push(Check::skip(name, "server is not reachable"));
        }
    }
    checks.push(match &entry {
        None => Check::skip("adapters", "needs --data-dir <server data dir>"),
        Some(Err(e)) => Check::fail("adapters", e.clone())
            .hint("pass the data dir the server runs with (`serve --data-dir`)"),
        Some(Ok(entry)) => check_adapters(entry),
    });
    checks.push(match (&entry, cfg.data_dir.as_deref()) {
        (Some(Ok(entry)), Some(data_dir)) => check_repo_config(data_dir, entry),
        (Some(Err(e)), _) => Check::fail("repo_config", e.clone())
            .hint("pass the data dir the server runs with (`serve --data-dir`)"),
        _ => Check::skip("repo_config", "needs --data-dir <server data dir>"),
    });
    checks.push(match &entry {
        None => Check::skip(PATH_HEADROOM, "needs --data-dir <server data dir>"),
        Some(Err(_)) => Check::skip(PATH_HEADROOM, "the repo entry could not be read"),
        Some(Ok(entry)) => check_path_headroom(entry, cfg.step_timeout),
    });
    checks.push(match &entry {
        None => Check::skip(TEST_SUITES, "needs --data-dir <server data dir>"),
        Some(Err(_)) => Check::skip(TEST_SUITES, "the repo entry could not be read"),
        Some(Ok(entry)) => check_test_suites(entry),
    });
    checks.push(if server_up {
        evaluate_diagnostics(&fetch_diagnostics(&http, cfg.step_timeout).await)
    } else {
        Check::skip(DIAGNOSTICS, "server is not reachable")
    });
    // Keep the documented order: run_tests last.
    if let Some(pos) = checks.iter().position(|c| c.name == "run_tests") {
        let run_tests = checks.remove(pos);
        checks.push(run_tests);
    }
    DoctorReport {
        repo: cfg.repo.clone(),
        checks,
    }
}

async fn check_server(http: &ProxyConfig, timeout: Duration) -> Check {
    let client = match HttpMcpClient::new(http) {
        Ok(client) => client,
        Err(e) => {
            return Check::fail("server", format!("cannot build an HTTP client: {e}"))
                .hint("check --url and --ca");
        }
    };
    let probe = async {
        let health = client
            .request_json(&join(&http.endpoint_url, "/healthz"), None)
            .await?;
        let ready = client
            .request_json(&join(&http.endpoint_url, "/readyz"), None)
            .await?;
        Ok::<_, crate::proxy::ProxyError>((health, ready))
    };
    match tokio::time::timeout(timeout, probe).await {
        Err(_) => Check::fail(
            "server",
            format!("no answer from {} within {timeout:?}", http.endpoint_url),
        )
        .hint("start the server (`sace-server serve`) or fix --url"),
        Ok(Err(e)) => Check::fail("server", format!("{}: {e}", http.endpoint_url))
            .hint("start the server (`sace-server serve`), or fix --url / --ca"),
        Ok(Ok(((hs, _), (rs, ready)))) if hs.is_success() && rs.is_success() => Check::ok(
            "server",
            format!(
                "{} healthy ({} repo(s), {} token(s))",
                http.endpoint_url,
                ready.get("repo_count").and_then(Value::as_u64).unwrap_or(0),
                ready
                    .get("token_count")
                    .and_then(Value::as_u64)
                    .unwrap_or(0),
            ),
        ),
        Ok(Ok(((hs, _), (rs, body)))) => {
            Check::fail("server", format!("/healthz {hs}, /readyz {rs}: {body}")).hint(
                "read the server log; `/readyz` fails while the token store or registry is broken",
            )
        }
    }
}

fn join(base: &str, path: &str) -> String {
    format!("{}{path}", base.trim_end_matches('/'))
}

async fn fetch_git_status(http: &ProxyConfig, cfg: &DoctorConfig) -> Result<Value, String> {
    let request = crate::git_client::GitStatusRequest {
        repo: cfg.repo.clone(),
        target_ref: cfg.target_ref.clone(),
        tracking_ref: Some(cfg.tracking_ref.clone()),
    };
    match tokio::time::timeout(
        cfg.step_timeout,
        crate::git_client::git_status(http, &request),
    )
    .await
    {
        Err(_) => Err(format!("git status timed out after {:?}", cfg.step_timeout)),
        Ok(result) => result.map_err(|e| e.to_string()),
    }
}

/// The `git` check from `GET /v1/repos/{repo}/git/status` and the remote head (`Some` only
/// when `repo_root` is known: `Ok(Some(sha))`, `Ok(None)` = no such remote, `Err` = unreachable).
pub fn evaluate_git(
    status: &Result<Value, String>,
    remote_head: Option<&Result<Option<String>, String>>,
    tracking_ref: &str,
    target_ref: &str,
    repo: &str,
) -> Check {
    let pull = format!("sace-server git pull --url <url> --repo {repo}");
    let status = match status {
        Ok(status) => status,
        Err(e) => {
            return Check::fail("git", format!("git status failed: {e}")).hint(format!(
                "does `{target_ref}` exist? check the token's repo access"
            ));
        }
    };
    let Some(tracking) = status.get("tracking_commit_id").and_then(Value::as_str) else {
        return if remote_head.is_some() {
            Check::fail(
                "git",
                format!("no `{tracking_ref}` tracking ref: the repo was never synced from Git"),
            )
            .hint(pull)
        } else {
            Check::skip(
                "git",
                format!("no `{tracking_ref}` tracking ref (repo not bridged to Git)"),
            )
        };
    };
    let synced = status
        .get("last_synced_git_sha")
        .and_then(Value::as_str)
        .unwrap_or("");
    if status
        .get("tracking_is_ancestor_of_target")
        .and_then(Value::as_bool)
        == Some(false)
    {
        return Check::fail(
            "git",
            format!("`{target_ref}` does not contain `{tracking_ref}` ({}): a pull did not merge", short(tracking)),
        )
        .hint(format!(
            "resolve the pull conflicts with `merge_branches` from `{tracking_ref}` into `{target_ref}`"
        ));
    }
    let ahead = status
        .get("target_ahead_commits")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let base = format!(
        "`{target_ref}` contains `{tracking_ref}` (git {}), {ahead} SACE commit(s) ahead",
        short(synced)
    );
    match remote_head {
        None => Check::ok(
            "git",
            format!("{base}; remote not compared (needs --data-dir)"),
        ),
        Some(Ok(None)) => Check::warn("git", format!("{base}; repo_root has no such remote"))
            .hint("pass --remote <name> for the remote `git pull` syncs from"),
        Some(Err(e)) => Check::warn("git", format!("{base}; remote unreachable: {e}"))
            .hint("check network / credentials for `git ls-remote` in repo_root"),
        Some(Ok(Some(head))) if head == synced => {
            Check::ok("git", format!("{base}; in step with the remote"))
        }
        Some(Ok(Some(head))) => Check::warn(
            "git",
            format!(
                "{base}; the remote moved to {} since the last pull",
                short(head)
            ),
        )
        .hint(format!("{pull} (or check the scheduled sync job)")),
    }
}

fn short(sha: &str) -> &str {
    sha.get(..12).unwrap_or(sha)
}

/// `git ls-remote --symref <remote> HEAD` in `repo_root`: the remote default branch's sha.
fn remote_head(root: &Path, remote: &str, timeout: Duration) -> Result<Option<String>, String> {
    let remotes = run_git(root, &["remote"], timeout)?;
    if !remotes.lines().any(|r| r.trim() == remote) {
        return Ok(None);
    }
    let out = run_git(root, &["ls-remote", remote, "HEAD"], timeout)?;
    Ok(out.split_whitespace().next().map(ToString::to_string))
}

/// Local state of `repo_root`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RepoRootState {
    Missing(String),
    NotGit(String),
    Checkout { head: String, dirty: Vec<String> },
}

fn repo_root_state(root: &Path, timeout: Duration) -> RepoRootState {
    if !root.is_dir() {
        return RepoRootState::Missing(root.display().to_string());
    }
    let head = match run_git(root, &["rev-parse", "HEAD"], timeout) {
        Ok(head) => head.trim().to_string(),
        Err(e) => return RepoRootState::NotGit(e),
    };
    let dirty = run_git(
        root,
        &["status", "--porcelain", "--untracked-files=no"],
        timeout,
    )
    .map(|s| {
        s.lines()
            .map(|l| l.trim().to_string())
            .filter(|l| !l.is_empty())
            .collect()
    })
    .unwrap_or_default();
    RepoRootState::Checkout { head, dirty }
}

/// The `repo_root` check: the host checkout must sit at the last pulled Git commit, clean,
/// because `run_tests` scaffolds unadapted files from it (#95).
pub fn evaluate_repo_root(state: &RepoRootState, last_synced: Option<&str>, repo: &str) -> Check {
    let pull = format!("sace-server git pull --url <url> --repo {repo}");
    match state {
        RepoRootState::Missing(path) => {
            Check::fail("repo_root", format!("`{path}` does not exist"))
                .hint("restore the checkout or re-register the repo with the right --root")
        }
        RepoRootState::NotGit(e) => Check::warn("repo_root", format!("not a Git checkout: {e}")),
        RepoRootState::Checkout { head, dirty } => {
            let Some(synced) = last_synced else {
                return Check::warn(
                    "repo_root",
                    format!("at {}; no pulled commit to compare", short(head)),
                )
                .hint(pull);
            };
            if head != synced {
                return Check::fail(
                    "repo_root",
                    format!(
                        "at {} but the last pull imported {}",
                        short(head),
                        short(synced)
                    ),
                )
                .hint(format!(
                    "{pull} fast-forwards a clean repo_root; or `git -C <repo_root> checkout {}`",
                    short(synced)
                ));
            }
            if dirty.is_empty() {
                Check::ok(
                    "repo_root",
                    format!("clean at the last pulled commit {}", short(head)),
                )
            } else {
                Check::warn(
                    "repo_root",
                    format!("at the last pulled commit but {} tracked file(s) modified", dirty.len()),
                )
                .hint("commit or discard host edits in repo_root; run_tests copies them into sandboxes")
            }
        }
    }
}

/// Run `git -C root args...` with `timeout`, never prompting for credentials.
fn run_git(root: &Path, args: &[&str], timeout: Duration) -> Result<String, String> {
    let mut cmd = sace_host::command("git");
    cmd.arg("-C")
        .arg(root)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null());
    let out = run_with_timeout(cmd, timeout)?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
    }
}

/// Spawn `cmd` and wait at most `timeout`, killing it on expiry (polls; no clock reads).
fn run_with_timeout(mut cmd: Command, timeout: Duration) -> Result<std::process::Output, String> {
    const TICK: Duration = Duration::from_millis(25);
    let mut child = cmd
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("cannot run {cmd:?}: {e}"))?;
    let stdout = drain(child.stdout.take());
    let stderr = drain(child.stderr.take());
    let ticks = timeout.as_millis() / TICK.as_millis();
    for _ in 0..=ticks {
        match child.try_wait() {
            Ok(Some(status)) => {
                return Ok(std::process::Output {
                    status,
                    stdout: stdout.join().unwrap_or_default(),
                    stderr: stderr.join().unwrap_or_default(),
                });
            }
            Ok(None) => std::thread::sleep(TICK),
            Err(e) => return Err(e.to_string()),
        }
    }
    let _ = child.kill();
    let _ = child.wait();
    Err(format!("timed out after {timeout:?}"))
}

fn drain<R: std::io::Read + Send + 'static>(pipe: Option<R>) -> std::thread::JoinHandle<Vec<u8>> {
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut pipe) = pipe {
            let _ = pipe.read_to_end(&mut buf);
        }
        buf
    })
}

/// `data_dir`'s registry entry of `repo` (read-only; nothing is spawned or written).
fn local_entry(data_dir: &Path, repo: &str) -> Result<RepoEntry, String> {
    if !data_dir.join(crate::registry::REGISTRY_FILE).is_file() {
        return Err(format!("no registry.json in `{}`", data_dir.display()));
    }
    let registry = RepoRegistry::open_at(data_dir).map_err(|e| e.to_string())?;
    registry.get_entry(repo).ok_or_else(|| {
        format!(
            "repo `{repo}` is not registered in `{}`",
            data_dir.display()
        )
    })
}

/// The `repo_config` check (#142): `main`'s `sace.toml` read from the repo DB (never from the
/// checkout) plus `{data_dir}/{repo}.local.toml`.
fn check_repo_config(data_dir: &Path, entry: &RepoEntry) -> Check {
    let store = match sace_store_sqlite::SqliteStore::open(&entry.db_path, 64) {
        Ok(store) => store,
        Err(e) => return Check::fail("repo_config", format!("cannot open the repo DB: {e}")),
    };
    let (text, paths) = match crate::repo_layout::snapshot_config_text(&store, "main") {
        Ok(found) => found,
        Err(e) => return Check::fail("repo_config", format!("cannot read sace.toml: {e}")),
    };
    let local = match crate::repo_layout::read_local_text(data_dir, &entry.repo_id) {
        Ok(local) => local,
        Err(e) => return Check::fail("repo_config", e),
    };
    let report = crate::repo_layout::ConfigReport::build(
        text.as_deref(),
        Some(&paths),
        local.as_deref(),
        &entry.adapters,
        entry.repo_root.as_deref(),
    );
    evaluate_repo_config(&report)
}

/// The `repo_config` check from a [`crate::repo_layout::ConfigReport`].
pub fn evaluate_repo_config(report: &crate::repo_layout::ConfigReport) -> Check {
    if !report.ok() {
        return Check::fail("repo_config", report.errors.join("; ")).hint(
            "fix sace.toml in a SACE transaction (the commit check names each key) and \
             local.toml in the data dir; `sace-server repo config check <file>` validates a draft",
        );
    }
    if !report.warnings.is_empty() {
        return Check::warn("repo_config", report.warnings.join("; "));
    }
    match &report.config {
        None if report.local.is_none() => Check::ok("repo_config", "no sace.toml (auto-detection)"),
        None => Check::ok("repo_config", "no sace.toml; local.toml is valid"),
        Some(config) => Check::ok(
            "repo_config",
            format!(
                "sace.toml is valid: {} adapter layout(s), {} test suite(s)",
                config.adapters.len(),
                config.tests.len()
            ),
        ),
    }
}

/// Name of the `test_suites` check (issue #298).
const TEST_SUITES: &str = "test_suites";

/// The `test_suites` check of the repo `entry`: the suites `main`'s `sace.toml` declares (read
/// from the repo DB), else the ones zero-config discovery finds in the host checkout, and
/// whether each one's program can start on this host.
fn check_test_suites(entry: &RepoEntry) -> Check {
    let Some(root) = entry.repo_root.as_deref() else {
        return Check::skip(TEST_SUITES, "repo has no repo_root");
    };
    let store = match sace_store_sqlite::SqliteStore::open(&entry.db_path, 64) {
        Ok(store) => store,
        Err(e) => return Check::fail(TEST_SUITES, format!("cannot open the repo DB: {e}")),
    };
    let config = match crate::repo_layout::snapshot_config_text(&store, "main") {
        Ok((None, _)) => None,
        Ok((Some(text), _)) => match sace_mcp::repo_config::RepoConfig::parse(&text) {
            Ok(config) => Some(config),
            Err(_) => return Check::skip(TEST_SUITES, "sace.toml is invalid (see repo_config)"),
        },
        Err(e) => return Check::fail(TEST_SUITES, format!("cannot read sace.toml: {e}")),
    };
    let declared = config
        .as_ref()
        .is_some_and(|config| !config.tests.is_empty());
    let suites: Vec<_> = sace_mcp::runner_impact::discover_test_suites(root, config.as_ref())
        .into_iter()
        .map(|suite| {
            let available = sace_mcp::runner_impact::suite_program_available(root, &suite);
            (suite, available)
        })
        .collect();
    evaluate_test_suites(&suites, declared)
}

/// The `test_suites` check from the suites a zero-argument `run_tests` would run (`declared`:
/// from `sace.toml`, else auto-detected), each with whether its program is available.
pub fn evaluate_test_suites(
    suites: &[(sace_mcp::repo_config::ResolvedSuite, bool)],
    declared: bool,
) -> Check {
    if suites.is_empty() {
        return Check::warn(
            TEST_SUITES,
            "no test suites: none declared in sace.toml and no test runner detected",
        )
        .hint("declare [tests.<name>] in sace.toml, or pass run_tests an explicit command");
    }
    let source = if declared {
        "declared in sace.toml"
    } else {
        "auto-detected"
    };
    let listed = suites
        .iter()
        .map(|(suite, _)| format!("{} (`{}`)", suite.name, suite.command.join(" ")))
        .collect::<Vec<_>>()
        .join(", ");
    let missing: Vec<String> = suites
        .iter()
        .filter(|(_, available)| !available)
        .map(|(suite, _)| {
            format!(
                "{} needs `{}`",
                suite.name,
                suite.command.first().map_or("", String::as_str)
            )
        })
        .collect();
    let detail = format!("{} suite(s) {source}: {listed}", suites.len());
    if missing.is_empty() {
        return Check::ok(TEST_SUITES, detail);
    }
    Check::warn(
        TEST_SUITES,
        format!("{detail}; not installed: {}", missing.join(", ")),
    )
    .hint(
        "install the missing test runner(s) on the server host, or declare the suite's command \
         in sace.toml [tests.<name>]",
    )
}

/// Name of the `path_headroom` check (issue #282).
const PATH_HEADROOM: &str = "path_headroom";

/// Fail when a projected path leaves less than this many chars below `MAX_PATH`: build tools
/// append their own suffixes (`.pyc`, `__pycache__/`, `.o`, temp names) to repo paths.
pub const PATH_HEADROOM_FAIL_BELOW: usize = 16;

/// Warn when a projected path leaves less than this many chars below `MAX_PATH`.
pub const PATH_HEADROOM_WARN_BELOW: usize = 40;

/// The `path_headroom` check of the repo `entry`: the test-slot workspace prefix `run_tests`
/// projects it under (on this host, with this process's scratch settings), its longest tracked
/// or untracked-but-not-ignored path, and (on Windows) the `LongPathsEnabled` registry value.
fn check_path_headroom(entry: &RepoEntry, timeout: Duration) -> Check {
    let Some(root) = entry.repo_root.as_deref() else {
        return Check::skip(PATH_HEADROOM, "repo has no repo_root");
    };
    let prefix = projected_scratch_prefix(root, &entry.repo_id);
    let listing = sace_host::git_ls_files(
        root,
        &["--cached", "--others", "--exclude-standard"],
        timeout,
    );
    let longest = listing.as_ref().and_then(|listing| {
        listing
            .paths
            .iter()
            .map(|path| (path.as_str(), path.chars().count()))
            .max_by_key(|(_, len)| *len)
    });
    let long_paths = if cfg!(windows) {
        windows_long_paths_enabled(timeout)
    } else {
        None
    };
    evaluate_path_headroom(&prefix, longest, long_paths, cfg!(windows))
}

/// The deepest directory `run_tests` projects the repo `repo_id` at `root` into: a server test
/// slot's workspace ([`crate::repo_backend::slot_workspace_dir_in`]) under the warm
/// `SACE_CARGO_TARGET_DIR` / `SACE_TEST_TARGET_DIR` when set, else under the per-process target
/// dir of the scratch root ([`sace_mcp::test_runner::scratch_base_dir_for_report`]; nothing is
/// created). Its cold-sync staging sibling and the plain `sace-run-tests-<pid>-<seq>` scratch
/// dir are never longer.
pub fn projected_scratch_prefix(root: &Path, repo_id: &str) -> PathBuf {
    use sace_mcp::test_runner::{
        per_process_target_dir_in, scratch_base_dir_for_report, warm_cargo_target_dir,
    };
    let pid = std::process::id();
    let target = ["SACE_CARGO_TARGET_DIR", "SACE_TEST_TARGET_DIR"]
        .into_iter()
        .find_map(|key| warm_cargo_target_dir(std::env::var_os(key).as_deref(), Some(root)))
        .unwrap_or_else(|| {
            per_process_target_dir_in(&scratch_base_dir_for_report(), Some(root), pid)
        });
    crate::repo_backend::slot_workspace_dir_in(&target, &format!("{repo_id}-pool-0"), pid, 0)
}

/// `reg query` the Windows `LongPathsEnabled` value: `Some(true)` when set to 1, `Some(false)`
/// when 0 or absent, `None` when `reg` cannot run or its answer is unrecognized.
fn windows_long_paths_enabled(timeout: Duration) -> Option<bool> {
    let mut cmd = sace_host::command("reg");
    cmd.args([
        "query",
        r"HKLM\SYSTEM\CurrentControlSet\Control\FileSystem",
        "/v",
        "LongPathsEnabled",
    ])
    .stdin(Stdio::null());
    let out = run_with_timeout(cmd, timeout).ok()?;
    if !out.status.success() {
        // `reg` exits 1 when the value does not exist: long paths are off.
        return out.status.code().filter(|code| *code == 1).map(|_| false);
    }
    parse_long_paths_enabled(&String::from_utf8_lossy(&out.stdout))
}

/// Parse `reg query ... /v LongPathsEnabled` output (`LongPathsEnabled    REG_DWORD    0x1`).
pub fn parse_long_paths_enabled(stdout: &str) -> Option<bool> {
    let line = stdout
        .lines()
        .find(|line| line.trim_start().starts_with("LongPathsEnabled"))?;
    let value = line.split_whitespace().last()?;
    let digits = value
        .strip_prefix("0x")
        .or_else(|| value.strip_prefix("0X"))?;
    u32::from_str_radix(digits, 16).ok().map(|value| value != 0)
}

/// The `path_headroom` check (issue #282): the worst-case path `run_tests` projects is the
/// `scratch_prefix` (a test-slot workspace) + a separator + the repo's longest relative path
/// (`(path, chars)`; `None` when no file could be listed). On Windows without
/// `LongPathsEnabled`, `Fail` once that reaches 260 chars (or leaves less than
/// [`PATH_HEADROOM_FAIL_BELOW`] chars), `Warn` below [`PATH_HEADROOM_WARN_BELOW`]; elsewhere it
/// only reports the numbers.
pub fn evaluate_path_headroom(
    scratch_prefix: &Path,
    longest_rel_path: Option<(&str, usize)>,
    long_paths_enabled: Option<bool>,
    is_windows: bool,
) -> Check {
    let max_path = sace_mcp::test_runner::WINDOWS_MAX_PATH;
    let prefix_len = scratch_prefix.to_string_lossy().chars().count();
    let (rel, rel_len) = longest_rel_path.unwrap_or(("", 0));
    let worst = prefix_len + 1 + rel_len;
    let headroom = max_path.saturating_sub(worst);
    let longest = if rel.is_empty() {
        "no repo file could be listed".to_string()
    } else {
        format!("longest repo path `{rel}` ({rel_len} chars)")
    };
    let detail = format!(
        "worst-case projected path {worst} chars: {prefix_len}-char scratch prefix {} + {longest}",
        scratch_prefix.display()
    );
    if !is_windows {
        return Check::ok(
            PATH_HEADROOM,
            format!("{detail}; no {max_path}-char MAX_PATH limit on this OS"),
        );
    }
    if long_paths_enabled == Some(true) {
        return Check::ok(
            PATH_HEADROOM,
            format!("{detail}; Windows LongPathsEnabled=1 lifts the {max_path}-char MAX_PATH"),
        );
    }
    let fix = "set SACE_SCRATCH_ROOT (or `sace-server serve --scratch-root`) to a short directory \
               such as C:\\.sace\\t and restart the server, or enable Windows long paths \
               (HKLM\\SYSTEM\\CurrentControlSet\\Control\\FileSystem LongPathsEnabled=1)";
    let state = match long_paths_enabled {
        Some(false) => "LongPathsEnabled is off",
        _ => "LongPathsEnabled is unknown",
    };
    if worst >= max_path || headroom < PATH_HEADROOM_FAIL_BELOW {
        Check::fail(
            PATH_HEADROOM,
            format!(
                "{detail}; only {headroom} of {max_path} MAX_PATH chars left ({state}): tools \
                 run by run_tests will report false missing files"
            ),
        )
        .hint(fix)
    } else if headroom < PATH_HEADROOM_WARN_BELOW {
        Check::warn(
            PATH_HEADROOM,
            format!("{detail}; {headroom} of {max_path} MAX_PATH chars left ({state})"),
        )
        .hint(fix)
    } else {
        Check::ok(
            PATH_HEADROOM,
            format!("{detail}; {headroom} of {max_path} MAX_PATH chars left ({state})"),
        )
    }
}

fn check_adapters(entry: &RepoEntry) -> Check {
    let reports = entry_pin_reports(entry);
    let probe = crate::registry::probe_adapters(&entry.adapters, entry.repo_root.as_deref());
    evaluate_adapters(&reports, probe.map_err(|e| e.to_string()))
}

/// The `adapters` check from the pin reports and a startup probe of every adapter.
pub fn evaluate_adapters(
    reports: &[crate::adapter_pin::PinReport],
    probe: Result<(), String>,
) -> Check {
    let summary = reports
        .iter()
        .map(|r| format!("{}={}", r.language, pin_label(r.state)))
        .collect::<Vec<_>>()
        .join(", ");
    if let Some(bad) = reports.iter().find(|r| r.state.is_failure()) {
        let mut check = Check::fail(
            "adapters",
            format!("{summary}: `{}` cannot start as recorded", bad.language),
        );
        if let Some(hint) = &bad.hint {
            check = check.hint(hint.clone());
        }
        return check;
    }
    if let Err(e) = probe {
        return Check::fail("adapters", format!("{summary}: {e}"))
            .hint("run the adapter command by hand to see why it does not start");
    }
    match reports.iter().find(|r| r.state.is_warning()) {
        Some(warn) => {
            let mut check = Check::warn("adapters", format!("all start; {summary}"));
            if let Some(hint) = &warn.hint {
                check = check.hint(hint.clone());
            }
            check
        }
        None => Check::ok("adapters", format!("all start; {summary}")),
    }
}

fn pin_label(state: PinState) -> &'static str {
    match state {
        PinState::Builtin => "builtin",
        PinState::Pinned => "pinned",
        PinState::SourceChanged => "source-changed",
        PinState::SourceMissing => "source-missing",
        PinState::PinMissing => "pin-missing",
        PinState::PinModified => "pin-modified",
        PinState::Unpinned => "unpinned",
        PinState::NotPinnable => "not-pinnable",
    }
}

/// The token's role as `tools/list` (full profile) reveals it: it lists exactly the tools the
/// caller may call, so `export_git` means admin, `commit` means commit, otherwise read.
pub fn role_from_tools(tools: &[String]) -> Role {
    if tools.iter().any(|t| t == "export_git") {
        Role::Admin
    } else if tools.iter().any(|t| t == "commit") {
        Role::Commit
    } else {
        Role::Read
    }
}

/// The `token` check.
pub fn evaluate_role(role: Role, min_role: Role, repo: &str) -> Check {
    let detail = format!("role {} on `{repo}`", role_name(role));
    if role >= min_role {
        Check::ok("token", detail)
    } else {
        Check::fail("token", format!("{detail}, below the required {}", role_name(min_role))).hint(
            format!(
                "mint one: sace-server token create --data-dir <dir> --agent <id> --role {} --repo {repo}",
                role_name(min_role)
            ),
        )
    }
}

fn role_name(role: Role) -> &'static str {
    match role {
        Role::Read => "read",
        Role::Commit => "commit",
        Role::Admin => "admin",
    }
}

/// `mcp`, `token` and `run_tests` over ONE fresh `sace-server proxy` child process.
async fn run_mcp_session(cfg: &DoctorConfig) -> Vec<Check> {
    let cfg = cfg.clone();
    tokio::task::spawn_blocking(move || mcp_session_blocking(&cfg))
        .await
        .unwrap_or_else(|e| vec![Check::fail("mcp", format!("doctor task failed: {e}"))])
}

fn mcp_session_blocking(cfg: &DoctorConfig) -> Vec<Check> {
    let mut proxy = match ProxyChild::spawn(cfg) {
        Ok(proxy) => proxy,
        Err(e) => {
            return vec![
                Check::fail("mcp", e).hint("is the `sace-server` binary on disk and runnable?"),
                Check::skip("token", "no MCP session"),
                Check::skip("run_tests", "no MCP session"),
            ];
        }
    };
    let mut checks = Vec::new();
    let init = proxy.call(
        1,
        "initialize",
        &json!({
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": { "name": "sace-doctor", "version": env!("CARGO_PKG_VERSION") },
        }),
    );
    let init = match init {
        Ok(reply) if reply.get("result").is_some() => reply,
        other => {
            let why = match other {
                Ok(reply) => reply.get("error").cloned().unwrap_or(reply).to_string(),
                Err(e) => e,
            };
            let stderr = proxy.stderr_tail();
            return vec![
                Check::fail("mcp", format!("initialize through a fresh proxy failed: {why}{stderr}"))
                    .hint("a 401/403 means a bad or revoked token (`sace-server token list`); a 404 an unregistered repo"),
                Check::skip("token", "no MCP session"),
                Check::skip("run_tests", "no MCP session"),
            ];
        }
    };
    proxy.notify("notifications/initialized");
    let server_version = init
        .pointer("/result/serverInfo/version")
        .and_then(Value::as_str)
        .unwrap_or("?")
        .to_string();
    let branches = proxy.call(
        2,
        "tools/call",
        &json!({ "name": "list_branches", "arguments": {} }),
    );
    let mcp = match branches.and_then(|r| tool_outcome(&r)) {
        Ok(_) if server_version == env!("CARGO_PKG_VERSION") => Check::ok(
            "mcp",
            format!("initialize + list_branches through a fresh proxy (server {server_version})"),
        ),
        Ok(_) => Check::warn(
            "mcp",
            format!(
                "round trip works, but the server runs {server_version} and this binary is {}",
                env!("CARGO_PKG_VERSION")
            ),
        )
        .hint("upgrade so the server, proxies and CLI run one version (`sace-server upgrade`)"),
        Err(e) => Check::fail("mcp", format!("list_branches failed: {e}"))
            .hint("read the server log for the failing tool call"),
    };
    let mcp_ok = mcp.status != CheckStatus::Fail;
    checks.push(mcp);

    let role = proxy
        .call(3, "tools/list", &json!({}))
        .ok()
        .and_then(|reply| {
            reply
                .pointer("/result/tools")
                .and_then(Value::as_array)
                .map(|tools| {
                    tools
                        .iter()
                        .filter_map(|t| {
                            t.get("name")
                                .and_then(Value::as_str)
                                .map(ToString::to_string)
                        })
                        .collect::<Vec<_>>()
                })
        });
    let role = role.map(|tools| role_from_tools(&tools));
    checks.push(match role {
        Some(role) => evaluate_role(role, cfg.min_role, &cfg.repo),
        None => Check::fail("token", "tools/list failed").hint("read the server log"),
    });

    checks.push(match (&cfg.test_command, role) {
        (None, _) => Check::skip("run_tests", "disabled (--no-run-tests)"),
        (_, _) if !mcp_ok => Check::skip("run_tests", "MCP round trip failed"),
        (_, Some(Role::Read) | None) => Check::skip("run_tests", "needs a commit or admin token"),
        (Some(command), Some(_)) => run_tests_check(
            &mut proxy,
            command,
            &cfg.target_ref,
            cfg.step_timeout,
            cfg.run_tests_timeout,
        ),
    });
    checks
}

fn run_tests_check(
    proxy: &mut ProxyChild,
    command: &[String],
    target_ref: &str,
    timeout: Duration,
    reply_timeout: Duration,
) -> Check {
    let Some((program, args)) = command.split_first() else {
        return Check::skip("run_tests", "empty --test-command");
    };
    let shown = command.join(" ");
    let timeout_ms = u64::try_from(timeout.as_millis())
        .unwrap_or(u64::MAX)
        .clamp(1_000, 300_000);
    let reply = proxy.call_within(
        reply_timeout.max(timeout),
        4,
        "tools/call",
        &json!({
            "name": "run_tests",
            "arguments": { "command": program, "args": args, "ref": target_ref, "timeout_ms": timeout_ms },
        }),
    );
    match reply.and_then(|r| tool_outcome(&r)) {
        Err(e) => Check::fail("run_tests", format!("`{shown}` could not run: {e}")).hint(
            "check the run_tests sandbox (test slots, disk space) in the server log; a cold sandbox on a large repo can need a longer --run-tests-timeout-ms",
        ),
        Ok(result) => {
            let passed = result
                .get("passed")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let ms = result
                .get("duration_ms")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            if passed {
                Check::ok(
                    "run_tests",
                    format!("`{shown}` passed in the sandbox ({ms} ms)"),
                )
            } else {
                let stderr: String = result
                    .get("stderr")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .chars()
                    .take(300)
                    .collect();
                Check::fail(
                    "run_tests",
                    format!(
                        "`{shown}` failed in the sandbox (exit {}, timed out {}): {stderr}",
                        result.get("exit_code").map_or_else(|| "?".to_string(), Value::to_string),
                        result.get("timed_out").and_then(Value::as_bool).unwrap_or(false),
                    ),
                )
                .hint("install the missing tool / dependency on the server host, or pick another --test-command")
            }
        }
    }
}

/// The tool's own `result` from a `tools/call` reply, or why the call failed.
fn tool_outcome(reply: &Value) -> Result<Value, String> {
    if let Some(error) = reply.get("error") {
        return Err(error.to_string());
    }
    let text = reply
        .pointer("/result/content/0/text")
        .and_then(Value::as_str)
        .ok_or_else(|| format!("unexpected reply {reply}"))?;
    let body: Value = serde_json::from_str(text).map_err(|e| format!("{e}: {text}"))?;
    if reply.pointer("/result/isError").and_then(Value::as_bool) == Some(true)
        || body.get("ok").and_then(Value::as_bool) == Some(false)
    {
        return Err(body.get("error").cloned().unwrap_or(body).to_string());
    }
    Ok(body.get("result").cloned().unwrap_or(Value::Null))
}

/// A `sace-server proxy` child speaking newline-delimited JSON-RPC on stdio.
struct ProxyChild {
    child: Child,
    lines: mpsc::Receiver<String>,
    stderr: std::thread::JoinHandle<Vec<u8>>,
    timeout: Duration,
}

/// `true` for the unified `sace` CLI, whose server commands live under `sace server`.
pub fn is_unified_cli(exe: &Path) -> bool {
    let name = exe
        .to_string_lossy()
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    name.strip_suffix(".exe").unwrap_or(&name) == "sace"
}

/// The stdio proxy subcommand of `exe`: `sace server proxy` or `sace-server proxy`.
pub fn proxy_subcommand(exe: &Path) -> &'static [&'static str] {
    if is_unified_cli(exe) {
        &["server", "proxy"]
    } else {
        &["proxy"]
    }
}

impl ProxyChild {
    fn spawn(cfg: &DoctorConfig) -> Result<Self, String> {
        let url = format!(
            "{}/v1/repos/{}/mcp?profile=full",
            cfg.url.trim_end_matches('/'),
            cfg.repo
        );
        let mut cmd = sace_host::command(&cfg.proxy_exe);
        cmd.args(proxy_subcommand(&cfg.proxy_exe))
            .args(["--url", &url, "--max-retries", "0"])
            // The token travels in the environment, never on a command line.
            .env("SACE_TOKEN", &cfg.token)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(ca) = &cfg.ca_pem {
            cmd.arg("--ca").arg(ca);
        }
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("cannot spawn `{} proxy`: {e}", cfg.proxy_exe.display()))?;
        let stdout = child.stdout.take();
        let (tx, lines) = mpsc::channel();
        std::thread::spawn(move || {
            if let Some(stdout) = stdout {
                for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                    if tx.send(line).is_err() {
                        break;
                    }
                }
            }
        });
        let stderr = drain(child.stderr.take());
        Ok(Self {
            child,
            lines,
            stderr,
            timeout: cfg.step_timeout,
        })
    }

    fn send(&mut self, message: &Value) -> Result<(), String> {
        let stdin = self.child.stdin.as_mut().ok_or("proxy stdin closed")?;
        writeln!(stdin, "{message}")
            .and_then(|()| stdin.flush())
            .map_err(|e| format!("proxy exited: {e}"))
    }

    fn notify(&mut self, method: &str) {
        let _ = self.send(&json!({ "jsonrpc": "2.0", "method": method }));
    }

    /// Send one request and wait for the reply with the same id.
    fn call(&mut self, id: u64, method: &str, params: &Value) -> Result<Value, String> {
        self.call_within(self.timeout, id, method, params)
    }

    /// [`Self::call`] waiting up to `timeout` for each reply line instead of the step timeout.
    fn call_within(
        &mut self,
        timeout: Duration,
        id: u64,
        method: &str,
        params: &Value,
    ) -> Result<Value, String> {
        self.send(&json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }))?;
        recv_reply_within(&self.lines, timeout, id, method)
    }

    /// The proxy's stderr after it was stopped, as a `: ...` suffix (empty when silent).
    fn stderr_tail(&mut self) -> String {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let handle = std::mem::replace(&mut self.stderr, std::thread::spawn(Vec::new));
        let text = String::from_utf8_lossy(&handle.join().unwrap_or_default())
            .trim()
            .to_string();
        if text.is_empty() {
            String::new()
        } else {
            format!(" (proxy: {})", text.chars().take(400).collect::<String>())
        }
    }
}

impl Drop for ProxyChild {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Read lines from the proxy until the JSON-RPC reply for `id` (or an unattributed error)
/// arrives, waiting up to `timeout` for each line.
fn recv_reply_within(
    lines: &mpsc::Receiver<String>,
    timeout: Duration,
    id: u64,
    method: &str,
) -> Result<Value, String> {
    loop {
        let line = lines
            .recv_timeout(timeout)
            .map_err(|_| format!("no reply to `{method}` within {timeout:?}"))?;
        let Ok(reply) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        // A refusal the server could not tie to a request (401 / 403 / 404) carries
        // `"id": null`: it answers this call too.
        let unattributed_error =
            reply.get("id").is_none_or(Value::is_null) && reply.get("error").is_some();
        if reply.get("id") == Some(&json!(id)) || unattributed_error {
            return Ok(reply);
        }
    }
}

/// Name of the `diagnostics` check (issue #304).
const DIAGNOSTICS: &str = "diagnostics";

async fn fetch_diagnostics(http: &ProxyConfig, timeout: Duration) -> Result<Value, String> {
    let client = HttpMcpClient::new(http).map_err(|e| format!("HTTP client: {e}"))?;
    let url = join(&http.endpoint_url, "/v1/health/diagnostics");
    match tokio::time::timeout(timeout, client.request_json(&url, None)).await {
        Err(_) => Err(format!(
            "/v1/health/diagnostics timed out after {timeout:?}"
        )),
        Ok(Err(e)) => Err(format!("/v1/health/diagnostics: {e}")),
        Ok(Ok((status, body))) if status.is_success() => Ok(body),
        Ok(Ok((status, body))) => Err(format!("/v1/health/diagnostics {status}: {body}")),
    }
}

/// Summarize `GET /v1/health/diagnostics` into a runtime doctor check (#304).
pub fn evaluate_diagnostics(result: &Result<Value, String>) -> Check {
    let diag = match result {
        Ok(diag) => diag,
        Err(err) => {
            return Check::warn(DIAGNOSTICS, err.clone())
                .hint("verify GET /v1/health/diagnostics is reachable with a Role::Read token");
        }
    };
    let rss = diag
        .pointer("/process/rss_mb")
        .and_then(Value::as_u64)
        .map_or_else(|| "n/a".to_owned(), |mb| format!("{mb} MiB"));
    let host_avail = diag
        .pointer("/memory/host_available_mb")
        .and_then(Value::as_u64)
        .map_or_else(|| "n/a".to_owned(), |mb| format!("{mb} MiB"));
    let cgroup_ws = diag
        .pointer("/memory/cgroup_working_set_mb")
        .and_then(Value::as_u64)
        .map(|mb| format!(", cgroup ws {mb} MiB"))
        .unwrap_or_default();
    let pressure = diag
        .pointer("/memory/pressure_level")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let used_mb = diag
        .pointer("/memory/budget_used_mb")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let eff_mb = diag
        .pointer("/memory/budget_effective_mb")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let compile_q = diag
        .pointer("/queues/compile_queue_depth")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let active_txs = diag
        .pointer("/queues/active_txs")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let total_repos = diag
        .pointer("/repos/total")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let healthy_repos = diag
        .pointer("/repos/healthy")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let degraded_repos = diag
        .pointer("/repos/degraded")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let degraded_adapters = diag
        .pointer("/repos/degraded_adapters")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    let failed_syncs = diag
        .pointer("/repos/failed_syncs")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    let summary = format!(
        "rss {rss}, host avail {host_avail}{cgroup_ws}, pressure {pressure}, budget {used_mb}/{eff_mb} MiB, compile queue {compile_q}, active txs {active_txs}, repos {healthy_repos}/{total_repos} healthy"
    );
    let unhealthy = matches!(pressure, "yellow" | "red")
        || degraded_repos > 0
        || degraded_adapters > 0
        || failed_syncs > 0
        || diag["status"].as_str() == Some("degraded");
    if unhealthy {
        Check::warn(
            DIAGNOSTICS,
            format!(
                "{summary} ({degraded_adapters} degraded adapter(s), {failed_syncs} failed sync(s))"
            ),
        )
        .hint("inspect GET /v1/health/diagnostics for memory pressure, degraded adapters, or failed git syncs")
    } else {
        Check::ok(DIAGNOSTICS, summary)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapter_pin::PinReport;

    fn report(language: &str, state: PinState, hint: Option<&str>) -> PinReport {
        PinReport {
            language: language.to_string(),
            command: vec![],
            state,
            hash: None,
            source: None,
            bundle: None,
            source_hash: None,
            hint: hint.map(ToString::to_string),
        }
    }

    fn status(tracking: Option<&str>, synced: &str, ancestor: Option<bool>) -> Value {
        json!({
            "target_ref": "main",
            "tracking_commit_id": tracking,
            "last_synced_git_sha": synced,
            "tracking_is_ancestor_of_target": ancestor,
            "target_ahead_commits": 2,
        })
    }

    const SHA: &str = "0123456789abcdef0123456789abcdef01234567";
    const OTHER: &str = "fedcba9876543210fedcba9876543210fedcba98";

    #[test]
    fn git_check_fails_when_main_lost_origin_main_and_warns_when_the_remote_moved() {
        let st = Ok(status(Some("c1"), SHA, Some(true)));
        let in_step = evaluate_git(
            &st,
            Some(&Ok(Some(SHA.to_string()))),
            "origin-main",
            "main",
            "r",
        );
        assert_eq!(in_step.status, CheckStatus::Ok, "{in_step:?}");
        let moved = evaluate_git(
            &st,
            Some(&Ok(Some(OTHER.to_string()))),
            "origin-main",
            "main",
            "r",
        );
        assert_eq!(moved.status, CheckStatus::Warn);
        assert!(moved.hint.unwrap().contains("git pull"));
        let unreachable = evaluate_git(&st, Some(&Err("dns".into())), "origin-main", "main", "r");
        assert_eq!(unreachable.status, CheckStatus::Warn);
        assert_eq!(
            evaluate_git(&st, None, "origin-main", "main", "r").status,
            CheckStatus::Ok
        );

        let diverged = evaluate_git(
            &Ok(status(Some("c1"), SHA, Some(false))),
            None,
            "origin-main",
            "main",
            "r",
        );
        assert_eq!(diverged.status, CheckStatus::Fail);
        assert!(diverged.hint.unwrap().contains("merge_branches"));
        let never_synced = Ok(status(None, "", None));
        assert_eq!(
            evaluate_git(&never_synced, Some(&Ok(None)), "origin-main", "main", "r").status,
            CheckStatus::Fail,
            "a Git checkout that was never pulled"
        );
        assert_eq!(
            evaluate_git(&never_synced, None, "origin-main", "main", "r").status,
            CheckStatus::Skip,
            "a repo not bridged to Git"
        );
        let refused = evaluate_git(&Err("404".into()), None, "origin-main", "main", "r");
        assert_eq!(refused.status, CheckStatus::Fail);
    }

    #[test]
    fn repo_root_check_requires_the_last_pulled_commit_and_flags_host_edits() {
        let at = |head: &str, dirty: &[&str]| RepoRootState::Checkout {
            head: head.to_string(),
            dirty: dirty.iter().map(ToString::to_string).collect(),
        };
        assert_eq!(
            evaluate_repo_root(&at(SHA, &[]), Some(SHA), "r").status,
            CheckStatus::Ok
        );
        let stale = evaluate_repo_root(&at(OTHER, &[]), Some(SHA), "r");
        assert_eq!(stale.status, CheckStatus::Fail);
        assert!(stale.hint.unwrap().contains("git pull"));
        assert_eq!(
            evaluate_repo_root(&at(SHA, &["M src/a.rs"]), Some(SHA), "r").status,
            CheckStatus::Warn
        );
        assert_eq!(
            evaluate_repo_root(&RepoRootState::Missing("/x".into()), Some(SHA), "r").status,
            CheckStatus::Fail
        );
        assert_eq!(
            evaluate_repo_root(&at(SHA, &[]), None, "r").status,
            CheckStatus::Warn
        );
    }

    #[test]
    fn adapters_check_fails_on_a_broken_pin_or_probe_and_warns_on_drift() {
        let healthy = [
            report("sql", PinState::Builtin, None),
            report("ts", PinState::Pinned, None),
        ];
        assert_eq!(evaluate_adapters(&healthy, Ok(())).status, CheckStatus::Ok);
        let drift = [report(
            "ts",
            PinState::SourceChanged,
            Some("promote with repo pin"),
        )];
        let warn = evaluate_adapters(&drift, Ok(()));
        assert_eq!(warn.status, CheckStatus::Warn);
        assert_eq!(warn.hint.as_deref(), Some("promote with repo pin"));
        let unpinned = [report("ts", PinState::Unpinned, Some("pin it"))];
        assert_eq!(
            evaluate_adapters(&unpinned, Ok(())).status,
            CheckStatus::Warn
        );
        let missing = [report("ts", PinState::PinMissing, Some("re-pin"))];
        assert_eq!(
            evaluate_adapters(&missing, Ok(())).status,
            CheckStatus::Fail
        );
        let dead = evaluate_adapters(&healthy, Err("failed its startup probe".into()));
        assert_eq!(dead.status, CheckStatus::Fail);
        assert!(dead.detail.contains("startup probe"));
    }

    #[test]
    fn token_role_comes_from_the_tools_the_role_may_call() {
        let names = |v: &[&str]| v.iter().map(ToString::to_string).collect::<Vec<_>>();
        assert_eq!(
            role_from_tools(&names(&["head", "read_symbol"])),
            Role::Read
        );
        assert_eq!(role_from_tools(&names(&["head", "commit"])), Role::Commit);
        assert_eq!(
            role_from_tools(&names(&["commit", "export_git"])),
            Role::Admin
        );
        assert_eq!(
            evaluate_role(Role::Commit, Role::Commit, "r").status,
            CheckStatus::Ok
        );
        let low = evaluate_role(Role::Read, Role::Commit, "r");
        assert_eq!(low.status, CheckStatus::Fail);
        assert!(low.hint.unwrap().contains("--role commit"));
    }

    #[test]
    fn path_headroom_fails_warns_or_passes_on_windows_without_long_paths() {
        // Issue #282: a ~273-char projected path failed with false missing-file errors.
        let prefix = Path::new(
            r"C:\Users\someone\AppData\Local\Temp\sace-test-target\0123456789abcdef-p12345\workspace-worth-pool-1-p12345-slot-0",
        );
        let prefix_len = prefix.to_string_lossy().chars().count();
        let rel_for = |headroom: usize| {
            let len = 260 - headroom - prefix_len - 1;
            ("x".repeat(len), len)
        };
        for (headroom, long_paths, want) in [
            (0, Some(false), CheckStatus::Fail),
            (15, None, CheckStatus::Fail),
            (16, Some(false), CheckStatus::Warn),
            (39, Some(false), CheckStatus::Warn),
            (40, Some(false), CheckStatus::Ok),
            (0, Some(true), CheckStatus::Ok),
        ] {
            let (rel, len) = rel_for(headroom);
            let check = evaluate_path_headroom(prefix, Some((&rel, len)), long_paths, true);
            assert_eq!(check.name, "path_headroom");
            assert_eq!(check.status, want, "headroom {headroom}: {check:?}");
            if want == CheckStatus::Ok {
                assert!(check.hint.is_none(), "{check:?}");
            } else {
                let hint = check.hint.unwrap();
                assert!(hint.contains("SACE_SCRATCH_ROOT"), "{hint}");
                assert!(hint.contains("LongPathsEnabled"), "{hint}");
            }
        }
        // Over the limit outright.
        let check = evaluate_path_headroom(prefix, Some(("a/b.py", 300)), Some(false), true);
        assert_eq!(check.status, CheckStatus::Fail);
        assert!(check.detail.contains("only 0 of 260"), "{}", check.detail);
        // A short scratch root restores the headroom for the same repo path.
        let (rel, len) = rel_for(10);
        let short = Path::new(r"C:\.sace\t\sace-t\01234567-p12345\w-89abcdef-p12345-s0");
        let check = evaluate_path_headroom(short, Some((&rel, len)), Some(false), true);
        assert_eq!(check.status, CheckStatus::Ok, "{check:?}");
    }

    #[test]
    fn path_headroom_only_reports_off_windows_and_without_files() {
        let prefix = Path::new("/tmp/sace-t/01234567-p1/w-89abcdef-p1-s0");
        let long = "d/".repeat(200);
        let check = evaluate_path_headroom(prefix, Some((&long, 400)), None, false);
        assert_eq!(check.status, CheckStatus::Ok);
        assert!(
            check.detail.contains("no 260-char MAX_PATH limit"),
            "{}",
            check.detail
        );
        let check = evaluate_path_headroom(prefix, None, None, true);
        assert_eq!(check.status, CheckStatus::Ok, "{check:?}");
        assert!(check.detail.contains("no repo file could be listed"));
    }

    #[test]
    fn long_paths_registry_value_is_parsed() {
        let on = "\r\nHKEY_LOCAL_MACHINE\\SYSTEM\\CurrentControlSet\\Control\\FileSystem\r\n    LongPathsEnabled    REG_DWORD    0x1\r\n\r\n";
        assert_eq!(parse_long_paths_enabled(on), Some(true));
        let off = "    LongPathsEnabled    REG_DWORD    0x0\n";
        assert_eq!(parse_long_paths_enabled(off), Some(false));
        assert_eq!(parse_long_paths_enabled("ERROR: not found"), None);
        assert_eq!(
            parse_long_paths_enabled("LongPathsEnabled REG_DWORD zz"),
            None
        );
    }

    #[test]
    fn projected_scratch_prefix_is_the_compact_slot_workspace_outside_the_repo() {
        let root = Path::new("/work/some/deep/repo");
        let prefix = projected_scratch_prefix(root, "repo-with-a-long-identifier");
        assert!(!prefix.starts_with(root), "{}", prefix.display());
        let name = prefix.file_name().and_then(|n| n.to_str()).unwrap();
        assert_eq!(
            sace_mcp::scratch_gc::parse_slot_workspace_pid(name),
            Some(std::process::id()),
            "{name}"
        );
        assert!(!name.contains("repo-with"), "{name}");
    }

    #[test]
    fn report_fails_only_on_a_failed_check_and_renders_one_line_per_check_with_hints() {
        let mut report = DoctorReport {
            repo: "r".to_string(),
            checks: vec![
                Check::ok("server", "up"),
                Check::warn("git", "remote moved").hint("pull"),
                Check::skip("run_tests", "disabled"),
            ],
        };
        assert!(report.ok());
        assert_eq!(report.to_json()["ok"], json!(true));
        report
            .checks
            .push(Check::fail("repo_root", "stale").hint("git pull"));
        assert!(!report.ok());
        let json = report.to_json();
        assert_eq!(json["ok"], json!(false));
        assert_eq!(json["checks"][3]["status"], json!("fail"));
        assert_eq!(json["checks"][3]["hint"], json!("git pull"));
        assert!(json["checks"][0].get("hint").is_none());
        let text = report.render_text();
        assert!(text.lines().next().unwrap().starts_with("ok   server"));
        assert!(text.contains("FAIL repo_root"));
        assert!(text.contains("fix: git pull"));
        assert!(text.trim_end().ends_with("1 check(s) failed for `r`"));
    }

    #[test]
    fn test_suites_check_lists_suites_and_warns_on_missing_runners_or_none() {
        let suite = |name: &str, command: &[&str]| sace_mcp::repo_config::ResolvedSuite {
            name: name.to_owned(),
            matches: Vec::new(),
            runner: None,
            narrow: None,
            command: command.iter().map(|word| (*word).to_owned()).collect(),
            cwd: None,
            env: Vec::new(),
        };
        let none = evaluate_test_suites(&[], false);
        assert_eq!(none.status, CheckStatus::Warn);
        assert!(none.detail.contains("no test runner detected"), "{none:?}");

        let rust = suite("rust", &["cargo", "nextest", "run", "--workspace"]);
        let vitest = suite("vitest", &["pnpm", "exec", "vitest", "run"]);
        let all = evaluate_test_suites(&[(rust.clone(), true), (vitest.clone(), true)], false);
        assert_eq!(all.status, CheckStatus::Ok, "{all:?}");
        assert!(
            all.detail.starts_with(
                "2 suite(s) auto-detected: rust (`cargo nextest run --workspace`), vitest"
            ),
            "{all:?}"
        );

        let declared = evaluate_test_suites(&[(rust.clone(), true)], true);
        assert!(
            declared.detail.contains("declared in sace.toml"),
            "{declared:?}"
        );

        let missing = evaluate_test_suites(&[(rust, true), (vitest, false)], false);
        assert_eq!(missing.status, CheckStatus::Warn);
        assert!(
            missing
                .detail
                .ends_with("not installed: vitest needs `pnpm`"),
            "{missing:?}"
        );
        assert!(missing.hint.is_some());
    }

    #[test]
    fn the_repos_own_declared_suites_win_over_detection() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(Path::parent)
            .unwrap();
        let config = sace_mcp::repo_config::RepoConfig::parse(
            &std::fs::read_to_string(root.join("sace.toml")).unwrap(),
        )
        .unwrap();
        let suites = sace_mcp::runner_impact::discover_test_suites(root, Some(&config));
        assert_eq!(
            suites.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(),
            config.tests.keys().map(String::as_str).collect::<Vec<_>>(),
            "explicit [tests.*] win over detection"
        );
    }

    #[test]
    fn run_with_timeout_kills_a_hung_command() {
        let (program, args): (&str, &[&str]) = if cfg!(windows) {
            (
                "powershell",
                &["-NoProfile", "-Command", "Start-Sleep -Seconds 30"],
            )
        } else {
            ("sleep", &["30"])
        };
        let mut cmd = sace_host::command(program);
        cmd.args(args);
        let err = run_with_timeout(cmd, Duration::from_millis(300)).unwrap_err();
        assert!(err.contains("timed out"), "{err}");
    }

    #[test]
    fn recv_reply_within_skips_notifications_and_times_out_when_silent() {
        // Non-JSON lines and notifications before the matching reply are skipped.
        let (tx, rx) = mpsc::channel();
        tx.send("not json".to_string()).unwrap();
        tx.send(json!({ "jsonrpc": "2.0", "method": "notifications/progress" }).to_string())
            .unwrap();
        tx.send(json!({ "jsonrpc": "2.0", "id": 4, "result": { "ok": true } }).to_string())
            .unwrap();
        let reply = recv_reply_within(&rx, Duration::from_secs(5), 4, "tools/call").unwrap();
        assert_eq!(reply["id"], json!(4));

        // An unattributed JSON-RPC error (`id: null`) answers the call immediately.
        let (tx, rx) = mpsc::channel();
        tx.send(
            json!({ "jsonrpc": "2.0", "id": null, "error": { "code": -32000, "message": "401" } })
                .to_string(),
        )
        .unwrap();
        let reply = recv_reply_within(&rx, Duration::from_secs(5), 4, "tools/call").unwrap();
        assert!(reply.get("error").is_some());

        // Silence past `timeout` fails with the configured deadline in the message.
        let (_tx, rx) = mpsc::channel::<String>();
        let err = recv_reply_within(&rx, Duration::from_millis(50), 4, "tools/call").unwrap_err();
        assert!(
            err.contains("no reply to `tools/call` within 50ms"),
            "{err}"
        );
    }

    #[test]
    fn diagnostics_check_summarizes_healthy_and_warns_on_degraded() {
        let healthy = evaluate_diagnostics(&Ok(json!({
            "ok": true,
            "status": "healthy",
            "process": { "rss_mb": 48 },
            "memory": {
                "host_available_mb": 4096,
                "cgroup_working_set_mb": 512,
                "pressure_level": "green",
                "budget_used_mb": 128,
                "budget_effective_mb": 2048,
            },
            "queues": { "compile_queue_depth": 0, "active_txs": 2 },
            "repos": {
                "total": 1,
                "healthy": 1,
                "degraded": 0,
                "degraded_adapters": [],
                "failed_syncs": [],
            },
        })));
        assert_eq!(healthy.name, "diagnostics");
        assert_eq!(healthy.status, CheckStatus::Ok);
        assert!(healthy.detail.contains("rss 48 MiB"), "{}", healthy.detail);
        assert!(
            healthy.detail.contains("cgroup ws 512 MiB"),
            "{}",
            healthy.detail
        );
        assert!(
            healthy.detail.contains("pressure green"),
            "{}",
            healthy.detail
        );
        assert!(
            healthy.detail.contains("active txs 2"),
            "{}",
            healthy.detail
        );

        let degraded = evaluate_diagnostics(&Ok(json!({
            "ok": true,
            "status": "degraded",
            "process": { "rss_mb": null },
            "memory": {
                "host_available_mb": 512,
                "pressure_level": "red",
                "budget_used_mb": 0,
                "budget_effective_mb": 0,
            },
            "queues": { "compile_queue_depth": 3, "active_txs": 1 },
            "repos": {
                "total": 1,
                "healthy": 0,
                "degraded": 1,
                "degraded_adapters": [{"repo_id": "a", "language": "ts", "health": "restarting"}],
                "failed_syncs": [{"repo_id": "a", "error": "timeout"}],
            },
        })));
        assert_eq!(degraded.status, CheckStatus::Warn);
        assert!(
            degraded.detail.contains("1 degraded adapter(s)"),
            "{}",
            degraded.detail
        );
        assert!(
            degraded.detail.contains("1 failed sync(s)"),
            "{}",
            degraded.detail
        );
        assert!(degraded.hint.is_some());

        let err = evaluate_diagnostics(&Err("404 not found".to_owned()));
        assert_eq!(err.status, CheckStatus::Warn);
        assert!(err.hint.is_some());
    }
}
