//! `sace-server upgrade --from <new binary>` (issue #140): upgrade a running server in one
//! command on Windows, macOS and Linux, rolling back the binary AND the data files when the new
//! server does not come up healthy. The unified CLI runs it as `sace server upgrade`.
//!
//! # Order
//!
//! 1. **Preflight** (nothing changes yet): take `<data-dir>/upgrade.lock`; the new binary runs
//!    and prints the same usage (`sace-server` or `sace`) as the installed one and differs from
//!    it; the binary's directory and `<data-dir>/backups` are writable; the stop / restart method
//!    is known; the running server passes the doctor's `server` + `mcp` checks (`--force` skips
//!    the health gate).
//! 2. **Stop** the running server. A server run by `sace service` is stopped through its service
//!    manager, so `launchd` / `systemd` / Task Scheduler never respawn it or lose track of it;
//!    `--stop-command` does it for any other supervisor (a server under one is never stopped
//!    behind its back). Otherwise write the stop file `serve` recorded (`$SACE_MANAGED_STOP`,
//!    which `sace down` also writes, or `<data-dir>/serve.stop`); after `--stop-timeout-ms` the
//!    process tree is force-killed (`taskkill /T /F`, `kill -TERM` then `-KILL`), which servers
//!    without the stop file need.
//! 3. **Back up** every repo DB (`*.sace.db` + `-wal` / `-shm` / `-journal`), `registry.json`,
//!    `tokens.json`, `session.key` and promotion journals into a private
//!    `<data-dir>/backups/upgrade-<UTC stamp>/`. The server is stopped, so the copy is
//!    consistent without the `SQLite` backup API.
//! 4. **Swap** the binary: rename the installed file to `<binary>.old-<stamp>` (Windows allows
//!    renaming a running executable but not overwriting it; running proxies keep their image),
//!    copy the new one beside it and rename it into place.
//! 5. **Restart** through the service manager, `--restart-command`, or the argv, working
//!    directory and environment `serve` recorded in `<data-dir>/serve.json`, detached from this
//!    process.
//! 6. **Wait** until `serve.json` names a new pid running the NEW binary's SHA-256 and
//!    `/healthz` answers.
//! 7. **Smoke test**: the doctor's `server`, `mcp`, `token`, `adapters` and `run_tests` checks
//!    (#141) through a fresh proxy of the new binary. Repo sync state (`git`, `repo_root`) is
//!    not the binary's health and never triggers a rollback.
//! 8. **Proxies**: list stdio proxies (`sace-server proxy`, `sace server proxy`, `sace mcp`)
//!    still running the old binary; `--stop-stale-proxies` ends them so their MCP clients
//!    reconnect through the new one.
//!
//! A failure in steps 4–7 stops the new server, restores the old binary and the backup, and
//! restarts the old server the same way. Nothing is restored while the new server may still
//! run.

use crate::doctor::{Check, CheckStatus, DoctorConfig, run_runtime_checks};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

/// Runtime record `serve` writes into its data dir after binding (removed on clean exit).
pub const SERVE_STATE_FILE: &str = "serve.json";

/// The stop file of a `serve` started without `$SACE_MANAGED_STOP`: it drains and exits once
/// this file exists.
pub const SERVE_STOP_FILE: &str = "serve.stop";

/// Where `upgrade` appends the restarted server's stdout / stderr (direct restarts only).
pub const UPGRADE_LOG_FILE: &str = "serve-upgrade.log";

/// Locked for the whole upgrade, so two upgrades of one data dir never interleave.
pub const UPGRADE_LOCK_FILE: &str = "upgrade.lock";

/// What a running `serve` records about itself (`<data-dir>/serve.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServeState {
    pub pid: u32,
    pub exe: PathBuf,
    pub exe_sha256: String,
    /// The full argument list after the program (`["serve", "--bind", ...]`, or
    /// `["server", "serve", ...]` for the unified `sace` CLI).
    pub args: Vec<String>,
    pub cwd: PathBuf,
    pub bind: String,
    pub version: String,
    /// The file whose creation stops this server ([`serve_stop_file`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_file: Option<PathBuf>,
    /// [`crate::service::supervisor`] at startup.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supervisor: Option<String>,
    /// The server's environment, so a restart starts it the same way (`SACE_MANAGED_STOP`,
    /// `SACE_WORKER_TOKEN`, `SACE_TOOL_PROFILE`, ...).
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

/// Record `state` (atomic `0600` replace: the argv and environment may carry tokens).
pub fn write_serve_state(data_dir: &Path, state: &ServeState) -> Result<(), String> {
    let bytes = serde_json::to_vec_pretty(state).map_err(|e| e.to_string())?;
    crate::registry::write_atomic(&data_dir.join(SERVE_STATE_FILE), &bytes)
        .map_err(|e| e.to_string())
}

/// The recorded `serve.json`, if any (a corrupt file reads as absent).
pub fn read_serve_state(data_dir: &Path) -> Option<ServeState> {
    let bytes = fs::read(data_dir.join(SERVE_STATE_FILE)).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// Remove `serve.json` on a clean exit, only when it still belongs to `pid`.
pub fn clear_serve_state(data_dir: &Path, pid: u32) {
    if read_serve_state(data_dir).is_some_and(|s| s.pid == pid) {
        let _ = fs::remove_file(data_dir.join(SERVE_STATE_FILE));
    }
}

/// The file whose creation stops this `serve`: `$SACE_MANAGED_STOP` (set by `sace up`, written
/// by `sace down`), or else `<data-dir>/serve.stop`, from which a stale request is cleared first.
pub fn serve_stop_file(data_dir: &Path) -> PathBuf {
    if let Some(path) = std::env::var_os("SACE_MANAGED_STOP").filter(|p| !p.is_empty()) {
        return std::path::absolute(&path).unwrap_or_else(|_| PathBuf::from(path));
    }
    let path = data_dir.join(SERVE_STOP_FILE);
    let _ = fs::remove_file(&path);
    path
}

/// Resolves once `path` exists.
pub async fn wait_for_stop_file(path: &Path) {
    while !matches!(tokio::fs::try_exists(path).await, Ok(true)) {
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// Ask the server whose stop file is `stop_file` to drain and exit.
pub fn request_stop(stop_file: &Path) -> Result<(), String> {
    crate::registry::write_atomic(stop_file, b"stop")
        .map_err(|e| format!("{}: {e}", stop_file.display()))
}

/// This process's environment (variables that are not UTF-8 are skipped).
pub fn current_env() -> BTreeMap<String, String> {
    std::env::vars_os()
        .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
        .collect()
}

/// SHA-256 (hex) of a file, streamed.
pub fn file_sha256(path: &Path) -> std::io::Result<String> {
    let mut file = fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(buf.get(..n).unwrap_or_default());
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(hex, "{byte:02x}");
    }
    Ok(hex)
}

/// `YYYYMMDDTHHMMSSZ` for a Unix time in milliseconds (UTC, proleptic Gregorian).
pub fn utc_stamp(unix_ms: u64) -> String {
    let secs = unix_ms / 1000;
    let days = i64::try_from(secs / 86_400).unwrap_or(0);
    let rem = secs % 86_400;
    // Howard Hinnant's civil-from-days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}{month:02}{day:02}T{:02}{:02}{:02}Z",
        rem / 3600,
        (rem / 60) % 60,
        rem % 60
    )
}

/// Wall-clock Unix time in ms through the codebase's injectable clock (`sace_mcp::SystemClock`).
pub fn wall_clock_ms() -> u64 {
    sace_engine::Clock::now_ms(&sace_mcp::SystemClock)
}

/// How the server is started again (a server run by `sace service` is always restarted through
/// the service manager).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Restart {
    /// The installed binary with the argv, working directory and environment recorded in
    /// `serve.json`.
    Recorded,
    /// An operator command (e.g. the script that launches the server with its environment).
    Command(Vec<String>),
}

/// Inputs of [`run_upgrade`].
#[derive(Debug, Clone)]
pub struct UpgradeConfig {
    /// The new `sace-server` (or `sace`) binary.
    pub from: PathBuf,
    /// The installed binary being replaced (what `serve` and the MCP proxies run).
    pub binary: PathBuf,
    pub data_dir: PathBuf,
    /// Doctor settings for the health gate and the smoke test (`proxy_exe` is overridden with
    /// [`Self::binary`]).
    pub doctor: DoctorConfig,
    pub restart: Restart,
    /// An operator command that stops the server through its supervisor (requires
    /// [`Restart::Command`]).
    pub stop_command: Option<Vec<String>>,
    /// The running server's pid when `serve.json` does not record it (older servers).
    pub pid: Option<u32>,
    pub stop_timeout: Duration,
    pub start_timeout: Duration,
    pub stop_stale_proxies: bool,
    /// Upgrade even when the running server is unhealthy or not running.
    pub force: bool,
    /// Unix time (ms) for the backup stamp and proxy ages; [`wall_clock_ms`] in production.
    pub now_ms: fn() -> u64,
}

/// One step of the report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Step {
    pub step: &'static str,
    pub status: CheckStatus,
    pub detail: String,
}

/// Outcome of [`run_upgrade`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UpgradeReport {
    /// `true` only when the new binary serves and passed the smoke test.
    pub upgraded: bool,
    /// `true` when a failure after the stop was rolled back to the old binary and data AND the
    /// old server answers again.
    pub rolled_back: bool,
    pub steps: Vec<Step>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backup_dir: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub previous_binary: Option<PathBuf>,
    /// Smoke-test checks of the new server (or of the restored one after a rollback).
    pub smoke: Vec<Check>,
    pub stale_proxies: Vec<ProxyProcess>,
}

impl UpgradeReport {
    pub fn to_json(&self) -> Value {
        json!(self)
    }

    pub fn render_text(&self) -> String {
        let mut lines: Vec<String> = self
            .steps
            .iter()
            .map(|s| format!("{} {:<8} {}", label(s.status), s.step, s.detail))
            .collect();
        for proxy in &self.stale_proxies {
            lines.push(format!(
                "     proxy    pid {} still runs the old binary{}",
                proxy.pid,
                if proxy.stopped { " (stopped)" } else { "" }
            ));
        }
        lines.push(if self.upgraded {
            "upgrade: done".to_string()
        } else if self.rolled_back {
            "upgrade: FAILED, rolled back to the previous binary and data".to_string()
        } else {
            "upgrade: FAILED".to_string()
        });
        lines.join("\n") + "\n"
    }
}

fn label(status: CheckStatus) -> &'static str {
    match status {
        CheckStatus::Ok => "ok  ",
        CheckStatus::Warn => "warn",
        CheckStatus::Fail => "FAIL",
        CheckStatus::Skip => "skip",
    }
}

/// A stdio MCP proxy process found on this host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ProxyProcess {
    pub pid: u32,
    pub command: String,
    pub stopped: bool,
}

/// The side effects of an upgrade, behind a seam so the order and the rollback decisions of
/// [`orchestrate`] are tested without real processes; [`RealHost`] is the implementation.
trait UpgradeHost {
    /// Validate the new binary and the restart method; `Err` aborts before any change.
    fn preflight(&mut self) -> Result<String, String>;
    /// The doctor's `server` + `mcp` checks against the running server.
    async fn healthy_before(&mut self) -> Result<String, String>;
    fn stop_old(&mut self) -> Result<String, String>;
    fn backup(&mut self) -> Result<PathBuf, String>;
    fn swap(&mut self) -> Result<PathBuf, String>;
    fn start(&mut self) -> Result<String, String>;
    /// Wait for the restarted server running the expected binary (`new`: the new binary).
    async fn wait_started(&mut self, new: bool) -> Result<String, String>;
    async fn smoke(&mut self) -> Vec<Check>;
    /// Stop whatever the upgrade started; `Err` when it may still be running.
    fn stop_new(&mut self) -> Result<String, String>;
    fn restore_binary(&mut self) -> Result<String, String>;
    fn restore_backup(&mut self) -> Result<String, String>;
    fn stale_proxies(&mut self, stop: bool) -> Vec<ProxyProcess>;
}

/// Checks of the smoke test that decide a rollback.
const SMOKE_CHECKS: &[&str] = &["server", "mcp", "token", "adapters", "run_tests"];

fn smoke_failed(checks: &[Check]) -> Option<String> {
    let failed: Vec<String> = checks
        .iter()
        .filter(|c| SMOKE_CHECKS.contains(&c.name) && c.status == CheckStatus::Fail)
        .map(|c| format!("{}: {}", c.name, c.detail))
        .collect();
    (!failed.is_empty()).then(|| failed.join("; "))
}

async fn orchestrate<H: UpgradeHost>(
    host: &mut H,
    force: bool,
    stop_proxies: bool,
) -> UpgradeReport {
    let mut report = UpgradeReport {
        upgraded: false,
        rolled_back: false,
        steps: Vec::new(),
        backup_dir: None,
        previous_binary: None,
        smoke: Vec::new(),
        stale_proxies: Vec::new(),
    };
    let push = |report: &mut UpgradeReport, step, result: Result<String, String>| -> bool {
        let ok = result.is_ok();
        let (status, detail) = match result {
            Ok(detail) => (CheckStatus::Ok, detail),
            Err(detail) => (CheckStatus::Fail, detail),
        };
        report.steps.push(Step {
            step,
            status,
            detail,
        });
        ok
    };
    if !push(&mut report, "preflight", host.preflight()) {
        return report;
    }
    match host.healthy_before().await {
        Ok(detail) => {
            push(&mut report, "health", Ok(detail));
        }
        Err(detail) if force => report.steps.push(Step {
            step: "health",
            status: CheckStatus::Warn,
            detail: format!("{detail} (continuing: --force)"),
        }),
        Err(detail) => {
            push(
                &mut report,
                "health",
                Err(format!(
                    "{detail}; fix the running server first, or pass --force"
                )),
            );
            return report;
        }
    }
    if !push(&mut report, "stop", host.stop_old()) {
        return report;
    }
    match host.backup() {
        Ok(dir) => {
            push(&mut report, "backup", Ok(dir.display().to_string()));
            report.backup_dir = Some(dir);
        }
        Err(e) => {
            push(&mut report, "backup", Err(e));
            // Nothing was swapped: bring the old server back as it was.
            let back = match host.start() {
                Ok(_) => host.wait_started(false).await,
                Err(e) => Err(e),
            };
            push(&mut report, "restart", back);
            return report;
        }
    }
    let failure = match host.swap() {
        Err(e) => {
            push(&mut report, "swap", Err(e));
            Some(())
        }
        Ok(previous) => {
            push(
                &mut report,
                "swap",
                Ok(format!("previous binary kept as {}", previous.display())),
            );
            report.previous_binary = Some(previous);
            let started = host.start();
            if push(&mut report, "start", started) {
                let up = host.wait_started(true).await;
                if push(&mut report, "wait", up) {
                    report.smoke = host.smoke().await;
                    match smoke_failed(&report.smoke) {
                        None => {
                            push(
                                &mut report,
                                "smoke",
                                Ok("server, mcp, token, adapters, run_tests pass".to_string()),
                            );
                            None
                        }
                        Some(why) => {
                            push(&mut report, "smoke", Err(why));
                            Some(())
                        }
                    }
                } else {
                    Some(())
                }
            } else {
                Some(())
            }
        }
    };
    if failure.is_none() {
        report.stale_proxies = host.stale_proxies(stop_proxies);
        let n = report.stale_proxies.len();
        report.steps.push(Step {
            step: "proxies",
            status: if n == 0 || stop_proxies { CheckStatus::Ok } else { CheckStatus::Warn },
            detail: match (n, stop_proxies) {
                (0, _) => "no proxy runs the old binary".to_string(),
                (n, true) => format!("stopped {n} proxy process(es) of the old binary; their MCP clients reconnect"),
                (n, false) => format!("{n} proxy process(es) still run the old binary: reconnect their MCP clients, or rerun with --stop-stale-proxies"),
            },
        });
        report.upgraded = true;
        return report;
    }
    // Roll back: new server down, old binary and data back, old server up. Restoring the data
    // under a server that still runs would corrupt it, so a failed stop ends the rollback.
    if !push(&mut report, "rollback", host.stop_new()) {
        let backup = report
            .backup_dir
            .as_deref()
            .map_or_else(|| "the backup".to_string(), |d| d.display().to_string());
        push(
            &mut report,
            "rollback",
            Err(format!(
                "the new server may still be running, so the binary and data were left as they \
                 are; stop it, then restore {backup} by hand"
            )),
        );
        return report;
    }
    let binary_restored = push(&mut report, "rollback", host.restore_binary());
    let data_restored = push(&mut report, "rollback", host.restore_backup());
    if binary_restored && data_restored {
        let restarted = host.start();
        if push(&mut report, "restart", restarted) {
            let up = host.wait_started(false).await;
            if push(&mut report, "restart", up) {
                report.smoke = host.smoke().await;
                report.rolled_back = true;
            }
        }
    }
    report
}

/// Run the upgrade (see the module docs).
pub async fn run_upgrade(cfg: UpgradeConfig) -> UpgradeReport {
    let force = cfg.force;
    let stop_proxies = cfg.stop_stale_proxies;
    let mut host = RealHost::new(cfg);
    orchestrate(&mut host, force, stop_proxies).await
}

/// How the running server is stopped and started.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Control {
    /// Its stop file, a forced stop after `--stop-timeout-ms`, then [`Restart`].
    Direct,
    /// `sace service stop` / `start`.
    Service,
    /// `--stop-command`, then `--restart-command`.
    Commands(Vec<String>),
}

/// Decide [`Control`] from the operator's commands and the supervisor `serve` recorded.
fn control_for(
    stop_command: Option<&[String]>,
    restart: &Restart,
    supervisor: Option<&str>,
) -> Result<Control, String> {
    if let Some(stop) = stop_command {
        return match restart {
            Restart::Command(_) => Ok(Control::Commands(stop.to_vec())),
            Restart::Recorded => Err("--stop-command needs --restart-command".to_string()),
        };
    }
    match (supervisor, restart) {
        (None, _) => Ok(Control::Direct),
        (Some(crate::service::SACE_SERVICE), Restart::Recorded) => Ok(Control::Service),
        (Some(crate::service::SACE_SERVICE), Restart::Command(_)) => Err(
            "the server runs under `sace service`, which upgrade stops and starts itself: drop \
             --restart-command, or pass --stop-command too"
                .to_string(),
        ),
        (Some(other), _) => Err(format!(
            "the server runs under {other}, which would restart it or lose track of it if it \
             were stopped directly: pass --stop-command and --restart-command that go through \
             {other}"
        )),
    }
}

/// Which CLI a `--help` output belongs to: `Some(true)` for the unified `sace` CLI,
/// `Some(false)` for `sace-server`, `None` for neither.
fn usage_kind(usage: &str) -> Option<bool> {
    if usage.contains("sace-server <command>") {
        Some(false)
    } else if usage.contains("sace <command>") {
        Some(true)
    } else {
        None
    }
}

fn cli_kind(binary: &Path) -> Result<bool, String> {
    let out = Command::new(binary)
        .arg("--help")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .map_err(|e| format!("cannot run `{}`: {e}", binary.display()))?;
    let usage = String::from_utf8_lossy(&out.stdout);
    match usage_kind(&usage) {
        Some(kind) if out.status.success() => Ok(kind),
        _ => Err(format!(
            "`{}` is not a sace-server or sace binary (`--help` failed)",
            binary.display()
        )),
    }
}

/// Create and remove a probe file in `dir` (created if missing).
fn check_writable(dir: &Path) -> Result<(), String> {
    let probe = dir.join(format!(".sace-upgrade-probe-{}", std::process::id()));
    fs::create_dir_all(dir)
        .and_then(|()| fs::write(&probe, b""))
        .and_then(|()| fs::remove_file(&probe))
        .map_err(|e| format!("`{}` is not writable: {e}", dir.display()))
}

/// The real host: files, processes and the doctor.
struct RealHost {
    cfg: UpgradeConfig,
    state: Option<ServeState>,
    control: Control,
    old_pid: Option<u32>,
    old_sha: String,
    new_sha: String,
    stamp: String,
    backup_dir: Option<PathBuf>,
    previous: Option<PathBuf>,
    /// The pid the expected server must NOT have (the one we last stopped).
    stopped_pid: Option<u32>,
    /// The process the last direct [`UpgradeHost::start`] spawned (the server on Unix, its
    /// `cmd.exe` wrapper on Windows), stopped even if it never recorded itself.
    spawned_pid: Option<u32>,
    swap_ms: u64,
    /// [`UPGRADE_LOCK_FILE`], held until the upgrade ends.
    lock: Option<fs::File>,
}

impl RealHost {
    fn new(cfg: UpgradeConfig) -> Self {
        let state = read_serve_state(&cfg.data_dir);
        let old_pid = cfg.pid.or_else(|| state.as_ref().map(|s| s.pid));
        let stamp = utc_stamp((cfg.now_ms)());
        Self {
            cfg,
            state,
            control: Control::Direct,
            old_pid,
            old_sha: String::new(),
            new_sha: String::new(),
            stamp,
            backup_dir: None,
            previous: None,
            stopped_pid: None,
            spawned_pid: None,
            swap_ms: 0,
            lock: None,
        }
    }

    fn doctor_config(&self) -> DoctorConfig {
        let mut doctor = self.cfg.doctor.clone();
        doctor.proxy_exe.clone_from(&self.cfg.binary);
        doctor
    }

    fn take_lock(&mut self) -> Result<(), String> {
        let path = self.cfg.data_dir.join(UPGRADE_LOCK_FILE);
        let file = fs::File::options()
            .create(true)
            .write(true)
            .truncate(false)
            .open(&path)
            .map_err(|e| format!("{}: {e}", path.display()))?;
        match file.try_lock() {
            Ok(()) => {
                self.lock = Some(file);
                Ok(())
            }
            Err(fs::TryLockError::WouldBlock) => Err(format!(
                "another upgrade of `{}` is running",
                self.cfg.data_dir.display()
            )),
            Err(fs::TryLockError::Error(e)) => Err(format!("{}: {e}", path.display())),
        }
    }

    /// The stop file of the server `state` describes (`serve.stop` for older records).
    fn stop_file_of(&self, state: Option<&ServeState>) -> PathBuf {
        state
            .and_then(|s| s.stop_file.clone())
            .unwrap_or_else(|| self.cfg.data_dir.join(SERVE_STOP_FILE))
    }

    /// Stop `pid` through `stop_file`, force-killing it after `--stop-timeout-ms`. The stop file
    /// is removed once it is gone, so the next server it watches (a restart keeps
    /// `$SACE_MANAGED_STOP`) does not exit at once.
    fn stop_pid(&self, pid: u32, stop_file: &Path) -> Result<String, String> {
        if !process_alive(pid) {
            return Ok(format!("pid {pid} was not running"));
        }
        request_stop(stop_file)?;
        let graceful = wait_exit(pid, self.cfg.stop_timeout);
        if !graceful {
            force_kill(pid);
        }
        let gone = graceful || wait_exit(pid, Duration::from_secs(10));
        let _ = fs::remove_file(stop_file);
        match (graceful, gone) {
            (true, _) => Ok(format!("pid {pid} stopped gracefully")),
            (false, true) => Ok(format!(
                "pid {pid} force-stopped after {:?} (servers without upgrade support ignore the stop file)",
                self.cfg.stop_timeout
            )),
            (false, false) => Err(format!("pid {pid} is still running after a forced stop")),
        }
    }

    /// Stop through the supervisor (`sace service` or `--stop-command`), then wait for `pid`.
    fn stop_supervised(&self, pid: Option<u32>) -> Result<String, String> {
        let how = match &self.control {
            Control::Service => {
                crate::service::control(false).map_err(|e| format!("sace service stop: {e}"))?;
                "sace service stop".to_string()
            }
            Control::Commands(command) => {
                run_to_completion(command)?;
                format!("`{}`", command.join(" "))
            }
            Control::Direct => return Err("not a supervised server".to_string()),
        };
        match pid {
            Some(pid) if !wait_exit(pid, self.cfg.stop_timeout) => Err(format!(
                "pid {pid} is still running {:?} after {how}",
                self.cfg.stop_timeout
            )),
            Some(pid) => Ok(format!("pid {pid} stopped by {how}")),
            None => Ok(format!("stopped by {how}")),
        }
    }

    /// Wait until `/healthz` answers (for a server that writes no `serve.json`).
    async fn wait_healthy(&self) -> Result<String, String> {
        let ticks = self.cfg.start_timeout.as_millis() / 250;
        for _ in 0..=ticks {
            if probe_health(&self.cfg.doctor).await {
                return Ok(format!(
                    "{} answers /healthz (the old server records no serve.json)",
                    self.cfg.doctor.url
                ));
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        Err(format!(
            "the old server did not answer /healthz within {:?}",
            self.cfg.start_timeout
        ))
    }
}

impl UpgradeHost for RealHost {
    fn preflight(&mut self) -> Result<String, String> {
        self.take_lock()?;
        let from = self.cfg.from.clone();
        let unified = cli_kind(&from)?;
        if cli_kind(&self.cfg.binary).map_err(|e| format!("installed binary: {e}"))? != unified {
            return Err(format!(
                "`{}` and `{}` are different CLIs (`sace` vs `sace-server`): install the new \
                 build of the same one",
                from.display(),
                self.cfg.binary.display()
            ));
        }
        self.new_sha = file_sha256(&from).map_err(|e| format!("{}: {e}", from.display()))?;
        self.old_sha = file_sha256(&self.cfg.binary)
            .map_err(|e| format!("installed binary `{}`: {e}", self.cfg.binary.display()))?;
        if self.new_sha == self.old_sha {
            return Err(format!(
                "`{}` is already installed at `{}` (same SHA-256)",
                from.display(),
                self.cfg.binary.display()
            ));
        }
        self.control = control_for(
            self.cfg.stop_command.as_deref(),
            &self.cfg.restart,
            self.state.as_ref().and_then(|s| s.supervisor.as_deref()),
        )?;
        if self.control == Control::Service {
            let managed =
                crate::service::installed_data_dir().map_err(|e| format!("sace service: {e}"))?;
            if !managed.is_some_and(|dir| same_file(&dir, &self.cfg.data_dir)) {
                return Err(format!(
                    "the server says it runs under `sace service`, but no installed service \
                     serves `{}`",
                    self.cfg.data_dir.display()
                ));
            }
        }
        match (&self.control, &self.cfg.restart, &self.state) {
            (Control::Direct, Restart::Recorded, None) => {
                return Err(format!(
                    "no {SERVE_STATE_FILE} in `{}` (the server predates upgrade support): pass \
                     --restart-command <the command that starts it> and --pid <its pid>",
                    self.cfg.data_dir.display()
                ));
            }
            (Control::Direct | Control::Service, Restart::Recorded, Some(state))
                if !same_file(&state.exe, &self.cfg.binary) =>
            {
                return Err(format!(
                    "the server runs `{}`, not `{}`: pass --binary {}",
                    state.exe.display(),
                    self.cfg.binary.display(),
                    state.exe.display()
                ));
            }
            _ => {}
        }
        if self.old_pid.is_none() && !self.cfg.force {
            return Err("no pid to stop: pass --pid, or --force when no server runs".to_string());
        }
        let bin_dir = self
            .cfg
            .binary
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        check_writable(bin_dir)?;
        check_writable(&self.cfg.data_dir.join("backups"))?;
        Ok(format!(
            "new binary {} ({}) replaces {} ({})",
            from.display(),
            short(&self.new_sha),
            self.cfg.binary.display(),
            short(&self.old_sha)
        ))
    }

    async fn healthy_before(&mut self) -> Result<String, String> {
        let mut doctor = self.doctor_config();
        doctor.test_command = None;
        doctor.data_dir = None;
        let report = run_runtime_checks(&doctor).await;
        let failed: Vec<String> = report
            .checks
            .iter()
            .filter(|c| matches!(c.name, "server" | "mcp") && c.status != CheckStatus::Ok)
            .map(|c| format!("{}: {}", c.name, c.detail))
            .collect();
        if failed.is_empty() {
            Ok("running server passes server + mcp".to_string())
        } else {
            Err(failed.join("; "))
        }
    }

    fn stop_old(&mut self) -> Result<String, String> {
        self.stopped_pid = self.old_pid;
        if self.control != Control::Direct {
            return self.stop_supervised(self.old_pid);
        }
        let Some(pid) = self.old_pid else {
            return Ok("no server running (--force)".to_string());
        };
        self.stop_pid(pid, &self.stop_file_of(self.state.as_ref()))
    }

    fn backup(&mut self) -> Result<PathBuf, String> {
        let dir = self
            .cfg
            .data_dir
            .join("backups")
            .join(format!("upgrade-{}", self.stamp));
        // Private: the backup holds `session.key` and `tokens.json`.
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder
            .create(&dir)
            .map_err(|e| format!("{}: {e}", dir.display()))?;
        let mut copied = 0;
        for file in backup_files(&self.cfg.data_dir)? {
            let Some(name) = file.file_name() else {
                continue;
            };
            fs::copy(&file, dir.join(name)).map_err(|e| format!("{}: {e}", file.display()))?;
            copied += 1;
        }
        if copied == 0 {
            return Err(format!(
                "nothing to back up in `{}`",
                self.cfg.data_dir.display()
            ));
        }
        self.backup_dir = Some(dir.clone());
        Ok(dir)
    }

    fn swap(&mut self) -> Result<PathBuf, String> {
        let binary = &self.cfg.binary;
        let mut old_name = binary
            .file_name()
            .map(ToOwned::to_owned)
            .unwrap_or_default();
        old_name.push(format!(".old-{}", self.stamp));
        let previous = binary.with_file_name(old_name);
        let mut tmp_name = binary
            .file_name()
            .map(ToOwned::to_owned)
            .unwrap_or_default();
        tmp_name.push(format!(".new-{}", self.stamp));
        let staged = binary.with_file_name(tmp_name);
        fs::copy(&self.cfg.from, &staged)
            .map_err(|e| format!("staging {}: {e}", staged.display()))?;
        if let Err(e) = rename_with_retry(binary, &previous) {
            let _ = fs::remove_file(&staged);
            return Err(format!("renaming the installed binary: {e}"));
        }
        if let Err(e) = rename_with_retry(&staged, binary) {
            // Put the old binary back where it was.
            let _ = rename_with_retry(&previous, binary);
            let _ = fs::remove_file(&staged);
            return Err(format!("installing the new binary: {e}"));
        }
        self.swap_ms = (self.cfg.now_ms)();
        self.previous = Some(previous.clone());
        Ok(previous)
    }

    fn start(&mut self) -> Result<String, String> {
        if self.control == Control::Service {
            crate::service::control(true).map_err(|e| format!("sace service start: {e}"))?;
            return Ok("started through sace service".to_string());
        }
        let (program, args, cwd, env) = match &self.cfg.restart {
            Restart::Recorded => {
                let state = self.state.as_ref().ok_or("no recorded serve command")?;
                let env = if state.env.is_empty() {
                    current_env()
                } else {
                    state.env.clone()
                };
                (
                    self.cfg.binary.clone(),
                    state.args.clone(),
                    Some(state.cwd.clone()),
                    env,
                )
            }
            Restart::Command(command) => {
                let (program, rest) = command.split_first().ok_or("empty --restart-command")?;
                (PathBuf::from(program), rest.to_vec(), None, current_env())
            }
        };
        let log_path = self.cfg.data_dir.join(UPGRADE_LOG_FILE);
        let cwd = cwd
            .filter(|c| c.is_dir())
            .unwrap_or_else(|| self.cfg.data_dir.clone());
        let pid = spawn_detached(&program, &args, &cwd, &log_path, &env)
            .map_err(|e| format!("cannot start `{}`: {e}", program.display()))?;
        self.spawned_pid = Some(pid);
        Ok(format!(
            "started `{}` (pid {pid}), output appended to {}",
            program.display(),
            log_path.display()
        ))
    }

    async fn wait_started(&mut self, new: bool) -> Result<String, String> {
        if !new && self.state.is_none() {
            // An old server that predates `serve.json` never writes one.
            return self.wait_healthy().await;
        }
        let want = if new {
            self.new_sha.clone()
        } else {
            self.old_sha.clone()
        };
        let ticks = self.cfg.start_timeout.as_millis() / 250;
        let mut last = String::from("no serve.json yet");
        for _ in 0..=ticks {
            if let Some(state) = read_serve_state(&self.cfg.data_dir) {
                if Some(state.pid) == self.stopped_pid {
                    last = format!("serve.json still names the stopped pid {}", state.pid);
                } else if state.exe_sha256 != want {
                    last = format!(
                        "pid {} runs binary {} instead of {}",
                        state.pid,
                        short(&state.exe_sha256),
                        short(&want)
                    );
                } else if probe_health(&self.cfg.doctor).await {
                    self.old_pid = Some(state.pid);
                    return Ok(format!(
                        "pid {} serves binary {} on {}",
                        state.pid,
                        short(&want),
                        state.bind
                    ));
                } else {
                    last = format!("pid {} has not answered /healthz yet", state.pid);
                }
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        Err(format!(
            "the server did not come up within {:?}: {last} (see {})",
            self.cfg.start_timeout,
            self.cfg.data_dir.join(UPGRADE_LOG_FILE).display()
        ))
    }

    async fn smoke(&mut self) -> Vec<Check> {
        run_runtime_checks(&self.doctor_config())
            .await
            .checks
            .into_iter()
            .filter(|c| SMOKE_CHECKS.contains(&c.name))
            .collect()
    }

    fn stop_new(&mut self) -> Result<String, String> {
        let recorded = read_serve_state(&self.cfg.data_dir)
            .filter(|s| Some(s.pid) != self.stopped_pid && process_alive(s.pid));
        if self.control != Control::Direct {
            let pid = recorded.as_ref().map(|s| s.pid);
            self.stopped_pid = pid.or(self.stopped_pid);
            return self.stop_supervised(pid);
        }
        let mut done = Vec::new();
        if let Some(state) = &recorded {
            self.stopped_pid = Some(state.pid);
            done.push(self.stop_pid(state.pid, &self.stop_file_of(Some(state)))?);
        }
        // A server that hangs before writing serve.json (or the wrapper that started it).
        if let Some(pid) = self.spawned_pid.take().filter(|pid| process_alive(*pid)) {
            if !wait_exit(pid, Duration::from_secs(2)) {
                force_kill(pid);
                if !wait_exit(pid, Duration::from_secs(10)) {
                    return Err(format!(
                        "started pid {pid} is still running after a forced stop"
                    ));
                }
            }
            done.push(format!("started pid {pid} stopped"));
        }
        Ok(if done.is_empty() {
            "the new server is not running".to_string()
        } else {
            done.join("; ")
        })
    }

    fn restore_binary(&mut self) -> Result<String, String> {
        let Some(previous) = self.previous.clone() else {
            return Ok("binary was not swapped".to_string());
        };
        let binary = &self.cfg.binary;
        if binary.exists() {
            let mut failed_name = binary
                .file_name()
                .map(ToOwned::to_owned)
                .unwrap_or_default();
            failed_name.push(format!(".failed-{}", self.stamp));
            rename_with_retry(binary, &binary.with_file_name(failed_name))
                .map_err(|e| format!("moving the new binary aside: {e}"))?;
        }
        rename_with_retry(&previous, binary)
            .map_err(|e| format!("restoring the old binary: {e}"))?;
        Ok(format!("restored {}", binary.display()))
    }

    fn restore_backup(&mut self) -> Result<String, String> {
        let Some(dir) = self.backup_dir.clone() else {
            return Ok("no backup taken".to_string());
        };
        // SQLite side files the new server created must not be replayed onto the old DB.
        for current in backup_files(&self.cfg.data_dir)? {
            let name = current
                .file_name()
                .map(ToOwned::to_owned)
                .unwrap_or_default();
            if !dir.join(&name).exists() {
                fs::remove_file(&current).map_err(|e| format!("{}: {e}", current.display()))?;
            }
        }
        let mut restored = 0;
        for entry in fs::read_dir(&dir).map_err(|e| format!("{}: {e}", dir.display()))? {
            let path = entry.map_err(|e| e.to_string())?.path();
            let Some(name) = path.file_name() else {
                continue;
            };
            fs::copy(&path, self.cfg.data_dir.join(name))
                .map_err(|e| format!("{}: {e}", path.display()))?;
            restored += 1;
        }
        Ok(format!(
            "restored {restored} data file(s) from {}",
            dir.display()
        ))
    }

    fn stale_proxies(&mut self, stop: bool) -> Vec<ProxyProcess> {
        let Some(previous) = self.previous.clone() else {
            return Vec::new();
        };
        let since_swap_ms = (self.cfg.now_ms)().saturating_sub(self.swap_ms);
        let mut found = list_stale_proxies(&self.cfg.binary, &previous, since_swap_ms);
        if stop {
            for proxy in &mut found {
                proxy.stopped = terminate(proxy.pid);
            }
        }
        found
    }
}

fn short(sha: &str) -> &str {
    sha.get(..12).unwrap_or(sha)
}

fn same_file(a: &Path, b: &Path) -> bool {
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

/// Run an operator command (`--stop-command`) to completion; `Err` unless it exits 0.
fn run_to_completion(command: &[String]) -> Result<(), String> {
    let (program, args) = command.split_first().ok_or("empty --stop-command")?;
    let out = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("cannot run `{program}`: {e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(format!(
            "`{}` failed ({}): {}",
            command.join(" "),
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    }
}

/// `/healthz` answers 2xx.
async fn probe_health(doctor: &DoctorConfig) -> bool {
    let cfg = crate::proxy::ProxyConfig {
        endpoint_url: doctor.url.clone(),
        bearer_token: doctor.token.clone(),
        ca_pem: doctor.ca_pem.clone(),
        max_retries: 0,
    };
    let Ok(client) = crate::proxy::HttpMcpClient::new(&cfg) else {
        return false;
    };
    let url = format!("{}/healthz", doctor.url.trim_end_matches('/'));
    matches!(
        tokio::time::timeout(Duration::from_secs(5), client.request_json(&url, None)).await,
        Ok(Ok((status, _))) if status.is_success()
    )
}

/// The data files an upgrade backs up and restores (top level of the data dir only).
fn backup_files(data_dir: &Path) -> Result<Vec<PathBuf>, String> {
    let mut files = Vec::new();
    for entry in fs::read_dir(data_dir).map_err(|e| format!("{}: {e}", data_dir.display()))? {
        let path = entry.map_err(|e| e.to_string())?.path();
        if !path.is_file() {
            continue;
        }
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let wanted = [
            ".sace.db",
            ".sace.db-wal",
            ".sace.db-shm",
            ".sace.db-journal",
        ]
        .iter()
        .any(|suffix| name.ends_with(suffix))
            || name.ends_with(".promotion.json")
            || matches!(
                name.as_str(),
                crate::registry::REGISTRY_FILE | "tokens.json" | "session.key"
            );
        if wanted {
            files.push(path);
        }
    }
    files.sort();
    Ok(files)
}

/// Rename, retrying briefly while Windows (antivirus, indexer, a just-exited image) holds the
/// file.
fn rename_with_retry(from: &Path, to: &Path) -> std::io::Result<()> {
    let mut attempt = 0u64;
    loop {
        match fs::rename(from, to) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied && attempt < 20 => {
                attempt += 1;
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(e) => return Err(e),
        }
    }
}

/// Start `program args` in `cwd` with exactly the environment `env` so it outlives this
/// process, appending its stdout and stderr to `log`. Returns the started process's pid.
///
/// On Windows a plain `CreateProcess` child inherits EVERY inheritable handle of this process,
/// including a stdout pipe that whoever runs `upgrade` (a script, an agent's tool) is reading
/// to EOF: they would hang until the restarted server exits. So the server is created through
/// WMI (`Win32_Process.Create`) instead: no inherited handles, outside this process tree and its
/// job object, with `env` passed as its `Win32_ProcessStartup.EnvironmentVariables`. WMI cannot
/// redirect output, so `cmd /c ... >> log 2>&1` does (see [`windows_command_line`]). The
/// request travels to PowerShell as ASCII JSON on stdin, never through a command line.
#[cfg(windows)]
fn spawn_detached(
    program: &Path,
    args: &[String],
    cwd: &Path,
    log: &Path,
    env: &BTreeMap<String, String>,
) -> Result<u32, String> {
    use std::io::Write as _;
    const SCRIPT: &str = "$ErrorActionPreference = 'Stop'; \
        $d = [Console]::In.ReadToEnd() | ConvertFrom-Json; \
        $startup = New-CimInstance -ClassName Win32_ProcessStartup -ClientOnly \
            -Property @{ EnvironmentVariables = [string[]]$d.env }; \
        $r = Invoke-CimMethod -ClassName Win32_Process -MethodName Create -Arguments @{ \
            CommandLine = $d.line; CurrentDirectory = $d.cwd; ProcessStartupInformation = $startup }; \
        if ($r.ReturnValue -ne 0) { [Console]::Error.WriteLine(\"Win32_Process.Create returned $($r.ReturnValue)\"); exit 1 }; \
        $r.ProcessId";
    let request = json!({
        "line": windows_command_line(program, args, log)?,
        "cwd": cwd.to_string_lossy(),
        "env": env.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>(),
    });
    let mut child = Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", SCRIPT])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("cannot run powershell: {e}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(ascii_json(&request).as_bytes())
            .map_err(|e| format!("powershell stdin: {e}"))?;
    }
    let out = child
        .wait_with_output()
        .map_err(|e| format!("powershell: {e}"))?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
    }
    String::from_utf8_lossy(&out.stdout)
        .trim()
        .parse()
        .map_err(|_| {
            format!(
                "unexpected Win32_Process.Create output: {}",
                String::from_utf8_lossy(&out.stdout).trim()
            )
        })
}

/// JSON with every non-ASCII character `\u`-escaped, so no console code page can mangle it.
#[cfg_attr(not(windows), allow(dead_code))]
fn ascii_json(value: &Value) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    for c in value.to_string().chars() {
        if c.is_ascii() {
            out.push(c);
        } else {
            let mut units = [0u16; 2];
            for unit in c.encode_utf16(&mut units) {
                let _ = write!(out, "\\u{unit:04x}");
            }
        }
    }
    out
}

/// `cmd.exe /d /s /c ""<program>" "<arg>" ... >> "<log>" 2>&1"`: `/s` strips exactly the outer
/// quotes, so every quoted word may contain spaces and `& | < > ^`. cmd.exe tracks quotes
/// without escapes and expands `%VAR%` even inside them, so a word with `"`, `%`, a line break
/// or NUL is refused. A trailing `\` is doubled so the program's argv parser does not read it as
/// escaping the closing quote.
#[cfg_attr(not(windows), allow(dead_code))]
fn windows_command_line(program: &Path, args: &[String], log: &Path) -> Result<String, String> {
    let program = program.to_string_lossy();
    let log = log.to_string_lossy();
    let words = std::iter::once(program.as_ref())
        .chain(args.iter().map(String::as_str))
        .chain(std::iter::once(log.as_ref()));
    for word in words {
        if let Some(bad) = word
            .chars()
            .find(|c| matches!(c, '"' | '%' | '\r' | '\n' | '\0'))
        {
            return Err(format!(
                "cannot pass `{}` through cmd.exe (it contains {:?})",
                word.escape_debug(),
                bad
            ));
        }
    }
    let quote = |word: &str| {
        let trailing = word.len() - word.trim_end_matches('\\').len();
        format!("\"{word}{}\"", "\\".repeat(trailing))
    };
    let inner = std::iter::once(program.as_ref())
        .chain(args.iter().map(String::as_str))
        .map(quote)
        .collect::<Vec<_>>()
        .join(" ");
    Ok(format!("cmd.exe /d /s /c \"{inner} >> \"{log}\" 2>&1\""))
}

/// Start `program args` in `cwd` with exactly the environment `env`, in its own process group
/// so it outlives this process, with stdout and stderr appended to `log` (Unix descriptors are
/// close-on-exec, so nothing else leaks into it). Returns the pid.
#[cfg(unix)]
fn spawn_detached(
    program: &Path,
    args: &[String],
    cwd: &Path,
    log: &Path,
    env: &BTreeMap<String, String>,
) -> Result<u32, String> {
    use std::os::unix::process::CommandExt;
    let out = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log)
        .map_err(|e| format!("{}: {e}", log.display()))?;
    let err = out.try_clone().map_err(|e| e.to_string())?;
    let child = Command::new(program)
        .args(args)
        .current_dir(cwd)
        .env_clear()
        .envs(env)
        .stdin(Stdio::null())
        .stdout(Stdio::from(out))
        .stderr(Stdio::from(err))
        .process_group(0)
        .spawn()
        .map_err(|e| e.to_string())?;
    Ok(reap_in_background(child))
}

/// Wait for `child` on a background thread, so a server this process starts and later stops
/// (a rollback) is reaped instead of lingering as a zombie that still looks alive.
#[cfg(unix)]
fn reap_in_background(mut child: std::process::Child) -> u32 {
    let pid = child.id();
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    pid
}

/// `true` while `pid` is running.
pub fn process_alive(pid: u32) -> bool {
    #[cfg(windows)]
    {
        Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/FO", "CSV", "/NH"])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .is_ok_and(|out| String::from_utf8_lossy(&out.stdout).contains(&format!("\"{pid}\"")))
    }
    #[cfg(unix)]
    {
        Command::new("kill")
            .args(["-0", &pid.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }
}

fn wait_exit(pid: u32, timeout: Duration) -> bool {
    let ticks = timeout.as_millis() / 200;
    for _ in 0..=ticks {
        if !process_alive(pid) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    false
}

/// End `pid` and its children (the `kill_tree` pattern of `sace-mcp`'s test runner): `taskkill
/// /T /F` on Windows; `SIGTERM` (which `serve` drains on), then `SIGKILL` elsewhere.
fn force_kill(pid: u32) {
    #[cfg(windows)]
    {
        let _ = Command::new("taskkill")
            .args(["/T", "/F", "/PID", &pid.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(unix)]
    {
        for signal in ["-TERM", "-KILL"] {
            let _ = Command::new("kill")
                .args([signal, &pid.to_string()])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
            if wait_exit(pid, Duration::from_secs(5)) {
                return;
            }
        }
    }
}

/// Stop one proxy (it has no children); `true` when it is gone.
fn terminate(pid: u32) -> bool {
    #[cfg(windows)]
    let _ = Command::new("taskkill")
        .args(["/F", "/PID", &pid.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    #[cfg(unix)]
    let _ = Command::new("kill")
        .args(["-TERM", &pid.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    wait_exit(pid, Duration::from_secs(5))
}

/// Stdio proxies still running the binary that `binary` replaced: those whose image is the
/// renamed `previous` file (Linux reads the exact image from `/proc`), or, where the image is
/// not exact (Windows, macOS), those started more than `since_swap_ms` ago.
fn list_stale_proxies(binary: &Path, previous: &Path, since_swap_ms: u64) -> Vec<ProxyProcess> {
    host_processes()
        .into_iter()
        .filter(|p| is_proxy_command(&p.command))
        .filter(|p| {
            let image = p.exe.as_deref().map(Path::new);
            let ours = image.is_none_or(|exe| same_file(exe, binary) || same_file(exe, previous));
            let old_image = image.is_some_and(|exe| same_file(exe, previous));
            let started_before_swap = p.age_ms.is_some_and(|age| age > since_swap_ms);
            ours && (old_image || (!p.exact_image && started_before_swap))
        })
        .map(|p| ProxyProcess {
            pid: p.pid,
            command: p.command,
            stopped: false,
        })
        .collect()
}

/// `true` for a stdio MCP proxy command line: `sace-server[.exe] proxy ...`,
/// `sace[.exe] server proxy ...` or `sace[.exe] mcp ...` (Windows or Unix paths on any host).
fn is_proxy_command(command: &str) -> bool {
    let words = split_command(command);
    let Some((program, rest)) = words.split_first() else {
        return false;
    };
    let name = program
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    let name = name.strip_suffix(".exe").unwrap_or(&name);
    let rest: Vec<&str> = rest.iter().map(String::as_str).collect();
    match name {
        "sace" => matches!(rest.as_slice(), ["mcp", ..] | ["server", "proxy", ..]),
        _ if name.starts_with("sace-server") => {
            matches!(rest.as_slice(), ["proxy", ..] | ["server", "proxy", ..])
        }
        _ => false,
    }
}

/// Whitespace split that keeps `"quoted paths with spaces"` together (Windows command lines).
fn split_command(command: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    for c in command.chars() {
        match c {
            '"' => quoted = !quoted,
            c if c.is_whitespace() && !quoted => {
                if !current.is_empty() {
                    words.push(std::mem::take(&mut current));
                }
            }
            c => current.push(c),
        }
    }
    if !current.is_empty() {
        words.push(current);
    }
    words
}

/// One process of [`host_processes`].
#[derive(Debug, Clone, PartialEq, Eq)]
struct HostProcess {
    pid: u32,
    exe: Option<String>,
    command: String,
    /// Upper bound of the process's age.
    age_ms: Option<u64>,
    /// `exe` is the running image itself (it follows the rename of the old binary), so the image
    /// alone tells old from new.
    exact_image: bool,
}

#[cfg(windows)]
fn host_processes() -> Vec<HostProcess> {
    let script = "Get-CimInstance Win32_Process -Filter \"Name like 'sace-server%' or Name = 'sace.exe'\" | \
                  ForEach-Object { [pscustomobject]@{ pid = $_.ProcessId; exe = $_.ExecutablePath; \
                  command = $_.CommandLine; age_ms = [int64]((Get-Date) - $_.CreationDate).TotalMilliseconds } } | \
                  ConvertTo-Json -Compress";
    let Ok(out) = Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", script])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    else {
        return Vec::new();
    };
    let Ok(value) = serde_json::from_slice::<Value>(&out.stdout) else {
        return Vec::new();
    };
    let rows = match value {
        Value::Array(rows) => rows,
        row @ Value::Object(_) => vec![row],
        _ => Vec::new(),
    };
    rows.iter()
        .filter_map(|row| {
            Some(HostProcess {
                pid: u32::try_from(row.get("pid")?.as_u64()?).ok()?,
                exe: row
                    .get("exe")
                    .and_then(Value::as_str)
                    .map(ToString::to_string),
                command: row.get("command").and_then(Value::as_str)?.to_string(),
                age_ms: row.get("age_ms").and_then(Value::as_u64),
                exact_image: false,
            })
        })
        .collect()
}

#[cfg(unix)]
fn host_processes() -> Vec<HostProcess> {
    // POSIX `-A` first. A BusyBox `ps` lists every process without it, may print headers and may
    // not know `etime` (the age is then unknown; Linux still names the exact image), so retry
    // with plainer forms while one fails or yields no rows.
    let Some((text, with_etime)) = [
        (&["-A", "-o", "pid=,etime=,args="][..], true),
        (&["-o", "pid,etime,args"][..], true),
        (&["-o", "pid,args"][..], false),
    ]
    .into_iter()
    .find_map(|(args, with_etime)| {
        let out = Command::new("ps")
            .args(args)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .ok()?;
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        (out.status.success()
            && text
                .lines()
                .any(|line| split_ps_row(line, with_etime).is_some()))
        .then_some((text, with_etime))
    }) else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|line| {
            let (pid, etime, args) = split_ps_row(line, with_etime)?;
            // `etime` truncates to whole seconds: the process may be up to 999 ms older.
            let age_ms = parse_etime(etime).map(|s| s * 1000 + 999);
            // Linux names the running image, renamed or not. Elsewhere the absolute program at
            // the front of the command line (an install path may hold spaces) names the binary
            // (other installations are left alone); a bare `sace-server` found on PATH cannot be
            // told apart and counts as ours.
            let image = fs::read_link(format!("/proc/{pid}/exe")).ok().map(|path| {
                let path = path.to_string_lossy().into_owned();
                path.strip_suffix(" (deleted)")
                    .map(str::to_owned)
                    .unwrap_or(path)
            });
            let exact_image = image.is_some();
            let (program, command) = ps_program(args, Path::is_file);
            Some(HostProcess {
                pid,
                exe: image.or(program),
                command,
                age_ms,
                exact_image,
            })
        })
        .collect()
}

/// `ps` elapsed time `[[dd-]hh:]mm:ss` in seconds.
#[cfg_attr(not(unix), allow(dead_code))]
fn parse_etime(etime: &str) -> Option<u64> {
    let (days, clock) = match etime.split_once('-') {
        Some((d, rest)) => (d.parse::<u64>().ok()?, rest),
        None => (0, etime),
    };
    let fields: Vec<u64> = clock
        .split(':')
        .map(str::parse)
        .collect::<Result<_, _>>()
        .ok()?;
    let (h, m, s) = match fields.as_slice() {
        [m, s] => (0, *m, *s),
        [h, m, s] => (*h, *m, *s),
        _ => return None,
    };
    Some(((days * 24 + h) * 60 + m) * 60 + s)
}

/// One `ps -o pid,etime,args` row (`with_etime`) or `ps -o pid,args` row as `(pid, etime, args)`,
/// `args` verbatim so an install path with spaces survives and `etime` empty without that
/// column; `None` for a header or malformed row.
#[cfg_attr(not(unix), allow(dead_code))]
fn split_ps_row(line: &str, with_etime: bool) -> Option<(u32, &str, &str)> {
    let (pid, rest) = line.trim_start().split_once(char::is_whitespace)?;
    let pid = pid.parse().ok()?;
    let rest = rest.trim_start();
    let (etime, args) = if with_etime {
        rest.split_once(char::is_whitespace).unwrap_or((rest, ""))
    } else {
        ("", rest)
    };
    Some((pid, etime, args.trim()))
}

/// The absolute program an unquoted Unix `args` line starts with, and the line with that program
/// double-quoted when it holds spaces (so [`split_command`] keeps it one word): the shortest
/// space-separated prefix `is_file` accepts (`/Users/A B/sace-server proxy` ->
/// `/Users/A B/sace-server`), else the first word. No program for a relative one.
#[cfg_attr(not(unix), allow(dead_code))]
fn ps_program(args: &str, is_file: impl Fn(&Path) -> bool) -> (Option<String>, String) {
    if !args.starts_with('/') {
        return (None, args.to_string());
    }
    let program = args
        .match_indices(' ')
        .map(|(end, _)| &args[..end])
        .chain(std::iter::once(args))
        .find(|prefix| is_file(Path::new(prefix)))
        .unwrap_or_else(|| args.split(' ').next().unwrap_or(args));
    let command = if program.contains(' ') && !program.contains('"') {
        format!("\"{program}\"{}", &args[program.len()..])
    } else {
        args.to_string()
    };
    (Some(program.to_string()), command)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utc_stamp_formats_unix_milliseconds() {
        assert_eq!(utc_stamp(0), "19700101T000000Z");
        assert_eq!(utc_stamp(1_764_617_400_000), "20251201T193000Z");
        assert_eq!(utc_stamp(951_782_400_000), "20000229T000000Z", "leap day");
    }

    #[test]
    fn proxy_command_lines_are_recognised_with_quoted_windows_paths() {
        assert!(is_proxy_command(
            r#""C:\Users\me\.sace\bin\sace-server.exe" proxy --url http://127.0.0.1:8443/v1/repos/r/mcp"#
        ));
        assert!(is_proxy_command(
            "/home/me/.sace/bin/sace-server proxy --url x"
        ));
        assert!(!is_proxy_command(
            "/home/me/.sace/bin/sace-server serve --bind x"
        ));
        assert!(!is_proxy_command("node proxy.js"));
    }

    #[test]
    fn unified_cli_mcp_bridges_and_server_proxies_are_proxy_commands() {
        assert!(is_proxy_command(
            r#""C:\Program Files\sace\SACE.EXE" mcp --repo r"#
        ));
        assert!(is_proxy_command("/usr/local/bin/sace mcp --remote x"));
        assert!(is_proxy_command("sace server proxy --url x"));
        assert!(is_proxy_command("/opt/sace-server server proxy --url x"));
        assert!(!is_proxy_command(
            "/usr/local/bin/sace server serve --data-dir d"
        ));
        assert!(!is_proxy_command("/usr/local/bin/sace up ."));
        assert!(!is_proxy_command("/usr/bin/saced mcp"));
    }

    #[test]
    fn help_output_identifies_the_sace_server_and_unified_sace_clis() {
        assert_eq!(usage_kind("sace-server <command> [options]\n"), Some(false));
        assert_eq!(
            usage_kind("sace <command> [options]\n\n  up ..."),
            Some(true)
        );
        assert_eq!(usage_kind("usage: git <command>"), None);
    }

    #[test]
    fn supervised_servers_stop_through_their_supervisor_or_are_refused() {
        use crate::service::SACE_SERVICE;
        let cmd = Restart::Command(vec!["systemctl".into()]);
        let stop = vec!["systemctl".to_string(), "stop".to_string()];
        assert_eq!(
            control_for(None, &Restart::Recorded, None),
            Ok(Control::Direct)
        );
        assert_eq!(control_for(None, &cmd, None), Ok(Control::Direct));
        assert_eq!(
            control_for(None, &Restart::Recorded, Some(SACE_SERVICE)),
            Ok(Control::Service)
        );
        assert!(control_for(None, &cmd, Some(SACE_SERVICE)).is_err());
        let refused = control_for(None, &Restart::Recorded, Some("systemd")).unwrap_err();
        assert!(refused.contains("--stop-command"), "{refused}");
        assert!(control_for(None, &cmd, Some("launchd")).is_err());
        assert_eq!(
            control_for(Some(&stop), &cmd, Some("systemd")),
            Ok(Control::Commands(stop.clone()))
        );
        assert!(control_for(Some(&stop), &Restart::Recorded, None).is_err());
    }

    #[test]
    fn windows_restart_request_is_ascii_json() {
        let path = "C:\\Users\\Zo\u{eb}\\\u{1f600}";
        let json = ascii_json(&json!({ "cwd": path }));
        assert!(json.is_ascii(), "{json}");
        let back: Value = serde_json::from_str(&json).unwrap();
        assert_eq!(back["cwd"], path);
    }

    #[test]
    fn windows_restart_line_quotes_paths_with_spaces_and_refuses_embedded_quotes() {
        let line = windows_command_line(
            Path::new(r"C:\Program Files\sace\sace-server.exe"),
            &[
                "serve".into(),
                "--data-dir".into(),
                r"C:\Users\me\.sace\data".into(),
            ],
            Path::new(r"C:\Users\me\.sace\data\serve-upgrade.log"),
        )
        .unwrap();
        assert_eq!(
            line,
            r#"cmd.exe /d /s /c ""C:\Program Files\sace\sace-server.exe" "serve" "--data-dir" "C:\Users\me\.sace\data" >> "C:\Users\me\.sace\data\serve-upgrade.log" 2>&1""#
        );
        for bad in ["a\"b", "100%", "%PATH%", "a\rb", "a\nb", "a\0b"] {
            assert!(
                windows_command_line(Path::new("x.exe"), &[bad.into()], Path::new("l")).is_err(),
                "{bad:?} must be refused"
            );
        }
        assert!(
            windows_command_line(Path::new("x.exe"), &[], Path::new(r"C:\100%\l")).is_err(),
            "the log path is checked too"
        );
        let line = windows_command_line(
            Path::new("x.exe"),
            &[r"C:\data dir\".into(), r"a\b".into()],
            Path::new("l"),
        )
        .unwrap();
        assert_eq!(
            line, r#"cmd.exe /d /s /c ""x.exe" "C:\data dir\\" "a\b" >> "l" 2>&1""#,
            "a trailing backslash is doubled so it cannot escape the closing quote"
        );
    }

    #[test]
    fn ps_elapsed_times_parse_to_seconds() {
        assert_eq!(parse_etime("05:03"), Some(303));
        assert_eq!(parse_etime("02:05:03"), Some(7503));
        assert_eq!(parse_etime("1-00:00:01"), Some(86_401));
        assert_eq!(parse_etime("x"), None);
    }

    #[test]
    fn ps_rows_keep_install_paths_with_spaces_and_skip_headers() {
        assert_eq!(
            split_ps_row(
                "  4242    01:02 /Users/A B/.sace/bin/sace-server proxy --url x",
                true
            ),
            Some((
                4242,
                "01:02",
                "/Users/A B/.sace/bin/sace-server proxy --url x"
            ))
        );
        assert_eq!(split_ps_row("  PID ELAPSED COMMAND", true), None);
        assert_eq!(split_ps_row("", true), None);
        // BusyBox `ps -o pid,args` (no `etime` column there).
        assert_eq!(
            split_ps_row("    7 /Users/A B/sace-server proxy", false),
            Some((7, "", "/Users/A B/sace-server proxy"))
        );
        assert_eq!(split_ps_row("PID   COMMAND", false), None);
        let installed = |path: &Path| path == Path::new("/Users/A B/.sace/bin/sace-server");
        let (program, command) =
            ps_program("/Users/A B/.sace/bin/sace-server proxy --url x", installed);
        assert_eq!(program.as_deref(), Some("/Users/A B/.sace/bin/sace-server"));
        assert_eq!(
            command,
            "\"/Users/A B/.sace/bin/sace-server\" proxy --url x"
        );
        assert!(is_proxy_command(&command));
        let (program, command) = ps_program("/usr/local/bin/sace mcp --repo r", |_: &Path| false);
        assert_eq!(program.as_deref(), Some("/usr/local/bin/sace"));
        assert_eq!(command, "/usr/local/bin/sace mcp --repo r");
        assert_eq!(
            ps_program("sace-server proxy", installed),
            (None, "sace-server proxy".to_string())
        );
    }

    #[test]
    fn serve_state_round_trips_and_only_its_own_pid_clears_it() {
        let dir = std::env::temp_dir().join(format!("sace-upgrade-state-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let state = ServeState {
            pid: 42,
            exe: PathBuf::from("/bin/sace-server"),
            exe_sha256: "ab".into(),
            args: vec!["serve".into()],
            cwd: dir.clone(),
            bind: "127.0.0.1:1".into(),
            version: "0.1.0".into(),
            stop_file: Some(dir.join(SERVE_STOP_FILE)),
            supervisor: None,
            env: BTreeMap::from([("SACE_TOOL_PROFILE".into(), "full".into())]),
        };
        write_serve_state(&dir, &state).unwrap();
        assert_eq!(read_serve_state(&dir), Some(state));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = fs::metadata(dir.join(SERVE_STATE_FILE))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600, "serve.json holds the environment");
        }
        // A record written before the stop file and environment were recorded still reads.
        let old: ServeState = serde_json::from_str(
            r#"{"pid":7,"exe":"x","exe_sha256":"s","args":[],"cwd":".","bind":"b","version":"v"}"#,
        )
        .unwrap();
        assert!(old.stop_file.is_none() && old.env.is_empty());
        clear_serve_state(&dir, 43);
        assert!(
            read_serve_state(&dir).is_some(),
            "another pid never clears it"
        );
        clear_serve_state(&dir, 42);
        assert!(read_serve_state(&dir).is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_stale_serve_stop_is_cleared_at_startup_and_a_new_request_is_seen() {
        let dir = std::env::temp_dir().join(format!("sace-upgrade-stop-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let stop = dir.join(SERVE_STOP_FILE);
        fs::write(&stop, "stop").unwrap();
        // `$SACE_MANAGED_STOP` would win; the test environment normally has none.
        if std::env::var_os("SACE_MANAGED_STOP").is_none() {
            assert_eq!(serve_stop_file(&dir), stop);
            assert!(
                !stop.exists(),
                "a stale request never stops the next server"
            );
        }
        request_stop(&stop).unwrap();
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                tokio::time::timeout(Duration::from_secs(5), wait_for_stop_file(&stop))
                    .await
                    .expect("the stop request is seen");
            });
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn backup_covers_repo_databases_and_admin_files_only() {
        let dir = std::env::temp_dir().join(format!("sace-upgrade-backup-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("adapters")).unwrap();
        for name in [
            "r.sace.db",
            "r.sace.db-wal",
            "r.sace.db-journal",
            "registry.json",
            "tokens.json",
            "session.key",
            "serve.json",
            "notes.txt",
        ] {
            fs::write(dir.join(name), name).unwrap();
        }
        let names: Vec<String> = backup_files(&dir)
            .unwrap()
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            names,
            [
                "r.sace.db",
                "r.sace.db-journal",
                "r.sace.db-wal",
                "registry.json",
                "session.key",
                "tokens.json"
            ]
        );
    }

    /// Scripted host: records every call, fails the steps named in `fail`.
    #[derive(Default)]
    struct FakeHost {
        calls: Vec<String>,
        fail: Vec<&'static str>,
        smoke_fails: bool,
        unhealthy: bool,
    }

    impl FakeHost {
        fn step(&mut self, name: &'static str) -> Result<String, String> {
            self.calls.push(name.to_string());
            if self.fail.contains(&name) {
                Err(format!("{name} failed"))
            } else {
                Ok(name.to_string())
            }
        }
    }

    impl UpgradeHost for FakeHost {
        fn preflight(&mut self) -> Result<String, String> {
            self.step("preflight")
        }
        async fn healthy_before(&mut self) -> Result<String, String> {
            self.calls.push("health".into());
            if self.unhealthy {
                Err("down".into())
            } else {
                Ok("up".into())
            }
        }
        fn stop_old(&mut self) -> Result<String, String> {
            self.step("stop_old")
        }
        fn backup(&mut self) -> Result<PathBuf, String> {
            self.step("backup").map(PathBuf::from)
        }
        fn swap(&mut self) -> Result<PathBuf, String> {
            self.step("swap").map(PathBuf::from)
        }
        fn start(&mut self) -> Result<String, String> {
            self.step("start")
        }
        async fn wait_started(&mut self, new: bool) -> Result<String, String> {
            self.step(if new { "wait_new" } else { "wait_old" })
        }
        async fn smoke(&mut self) -> Vec<Check> {
            self.calls.push("smoke".into());
            let status = if self.smoke_fails {
                CheckStatus::Fail
            } else {
                CheckStatus::Ok
            };
            vec![Check {
                name: "mcp",
                status,
                detail: String::new(),
                hint: None,
            }]
        }
        fn stop_new(&mut self) -> Result<String, String> {
            self.step("stop_new")
        }
        fn restore_binary(&mut self) -> Result<String, String> {
            self.step("restore_binary")
        }
        fn restore_backup(&mut self) -> Result<String, String> {
            self.step("restore_backup")
        }
        fn stale_proxies(&mut self, _stop: bool) -> Vec<ProxyProcess> {
            self.calls.push("proxies".into());
            Vec::new()
        }
    }

    fn run(host: &mut FakeHost, force: bool) -> UpgradeReport {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(orchestrate(host, force, false))
    }

    const ROLLBACK: [&str; 6] = [
        "stop_new",
        "restore_binary",
        "restore_backup",
        "start",
        "wait_old",
        "smoke",
    ];

    #[test]
    fn successful_upgrade_runs_every_step_in_order() {
        let mut host = FakeHost::default();
        let report = run(&mut host, false);
        assert!(report.upgraded && !report.rolled_back);
        assert_eq!(
            host.calls,
            [
                "preflight",
                "health",
                "stop_old",
                "backup",
                "swap",
                "start",
                "wait_new",
                "smoke",
                "proxies"
            ]
        );
    }

    #[test]
    fn a_new_server_that_never_comes_up_restores_the_old_binary_and_data() {
        let mut host = FakeHost {
            fail: vec!["wait_new"],
            ..FakeHost::default()
        };
        let report = run(&mut host, false);
        assert!(!report.upgraded);
        assert!(report.rolled_back);
        let tail: Vec<&str> = host.calls.iter().skip(7).map(String::as_str).collect();
        assert_eq!(tail, ROLLBACK);
    }

    #[test]
    fn a_failed_smoke_test_rolls_back() {
        let mut host = FakeHost {
            smoke_fails: true,
            ..FakeHost::default()
        };
        let report = run(&mut host, false);
        assert!(!report.upgraded && report.rolled_back);
        assert!(host.calls.contains(&"restore_backup".to_string()));
        assert_eq!(report.steps.iter().filter(|s| s.step == "smoke").count(), 1);
    }

    #[test]
    fn nothing_changes_when_preflight_or_the_health_gate_fails() {
        let mut host = FakeHost {
            fail: vec!["preflight"],
            ..FakeHost::default()
        };
        assert!(!run(&mut host, false).upgraded);
        assert_eq!(host.calls, ["preflight"]);

        let mut host = FakeHost {
            unhealthy: true,
            ..FakeHost::default()
        };
        let report = run(&mut host, false);
        assert!(!report.upgraded && !report.rolled_back);
        assert_eq!(host.calls, ["preflight", "health"]);
        assert!(report.steps[1].detail.contains("--force"));

        let mut forced = FakeHost {
            unhealthy: true,
            ..FakeHost::default()
        };
        assert!(
            run(&mut forced, true).upgraded,
            "--force upgrades a dead server"
        );
    }

    #[test]
    fn a_new_server_that_cannot_be_stopped_leaves_the_binary_and_data_untouched() {
        let mut host = FakeHost {
            fail: vec!["wait_new", "stop_new"],
            ..FakeHost::default()
        };
        let report = run(&mut host, false);
        assert!(!report.upgraded && !report.rolled_back);
        assert_eq!(host.calls.last().map(String::as_str), Some("stop_new"));
        assert!(!host.calls.contains(&"restore_backup".to_string()));
        assert!(!host.calls.contains(&"restore_binary".to_string()));
        let last = report.steps.last().unwrap();
        assert_eq!(last.status, CheckStatus::Fail);
        assert!(
            last.detail.contains("may still be running"),
            "{}",
            last.detail
        );
    }

    #[test]
    fn rolled_back_is_reported_only_when_the_old_server_answers_again() {
        let mut host = FakeHost {
            fail: vec!["wait_new", "wait_old"],
            ..FakeHost::default()
        };
        let report = run(&mut host, false);
        assert!(!report.upgraded);
        assert!(!report.rolled_back, "the old server never came back");
        assert!(host.calls.contains(&"restore_backup".to_string()));

        let mut host = FakeHost {
            fail: vec!["wait_new", "restore_binary"],
            ..FakeHost::default()
        };
        assert!(!run(&mut host, false).rolled_back);
        assert!(!host.calls.contains(&"wait_old".to_string()));
    }

    #[test]
    fn a_failed_backup_restarts_the_untouched_old_server_without_swapping() {
        let mut host = FakeHost {
            fail: vec!["backup"],
            ..FakeHost::default()
        };
        let report = run(&mut host, false);
        assert!(!report.upgraded && !report.rolled_back);
        assert_eq!(
            host.calls,
            [
                "preflight",
                "health",
                "stop_old",
                "backup",
                "start",
                "wait_old"
            ]
        );
    }
}
