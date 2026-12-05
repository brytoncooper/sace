//! Garbage collection of orphaned scratch and per-process Cargo target directories (#231).
//!
//! `run_tests` builds into `<scratch>/sace-t/<8 hex>-p<pid>`
//! ([`crate::test_runner::per_process_target_dir`], under
//! [`crate::test_runner::scratch_base_dir`]) and stages every run in
//! `<scratch>/sace-run-tests-<pid>-<seq>`; `export_pr` clones into `<temp>/sace-exportpr-<pid>-<seq>`
//! (`sace-git` strips the `-` from its `export-pr` tag); Git sync and PR slicing stage in
//! `<temp>/sace-sync-<pid>-<seq>` / `<temp>/sace-slice-<pid>-<seq>`; `sace-server` test slots sync
//! into `<warm target>/w-<8 hex>-p<pid>-s<n>` ([`slot_workspace_name`]), staging a cold sync in
//! the sibling `<warm target>/.st-<pid>-<seq>`. The names are compact so deep repositories stay
//! under Windows' `MAX_PATH` (issue #282); the legacy `sace-test-target/<16 hex>-p<pid>`,
//! `workspace-<repo key>-p<pid>-slot-<n>` and `.workspace-...-slot-<n>.staging-<pid>-<seq>` names
//! are still recognized so older processes' directories are reaped too. Every name is recognized
//! by ONE table ([`SCRATCH_PREFIXES`], [`classify_scratch`], [`parse_target_pid`],
//! [`parse_slot_workspace_pid`], [`parse_slot_staging_pid`]). A crashed,
//! killed or restarted process never removes its own, so [`sweep_stale_scratch`] reaps the ones
//! whose owner is gone. Opting a server in is explicit instance state ([`ScratchGcConfig`] on
//! [`crate::McpServer`]), never a process global.
//!
//! Safety rules, in order:
//! - only exact SACE names are touched (strict `<8|16 hex>-p<pid>` / `<prefix><pid>-<seq>`), never a
//!   symlink, never anything that is not a real directory;
//! - this process's own directories are never swept (their RAII guards own them);
//! - a target dir is removed only when its owner PID is definitely dead: a live or unverifiable
//!   PID always keeps it, and the size cap never overrides that;

use serde::Serialize;
use serde_json::Value;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime};

/// Directory under the scratch root holding every per-process `run_tests` Cargo target dir.
pub const TARGET_ROOT: &str = "sace-t";

/// The pre-#282 [`TARGET_ROOT`], still swept so older processes' target dirs are reaped.
pub const LEGACY_TARGET_ROOT: &str = "sace-test-target";

/// Every per-process target-dir root a sweep visits under a scratch root.
pub const TARGET_ROOTS: [&str; 2] = [TARGET_ROOT, LEGACY_TARGET_ROOT];

/// Default `max_age` (TTL) of a dead owner's scratch dir (`SACE_SCRATCH_MAX_AGE_SECS`). Every
/// removal needs the owner PID confirmed dead: a live or unverifiable owner's directory is never
/// removed, whatever its age, and the size cap never overrides that.
pub const DEFAULT_MAX_AGE_SECS: u64 = 3_600;

/// Every top-level `<temp>/<prefix><pid>-<seq>` SACE scratch name and its kind: the ONE list
/// [`classify_scratch`] (and so every sweep) recognizes.
pub const SCRATCH_PREFIXES: [(&str, ScratchKind); 5] = [
    // `test_runner::ScratchDir::create`.
    ("sace-run-tests-", ScratchKind::RunTests),
    // `sace-git`'s `scratch_dir("export-pr")` (the `-` is stripped) and the hyphenated spelling.
    ("sace-exportpr-", ScratchKind::ExportPr),
    ("sace-export-pr-", ScratchKind::ExportPr),
    ("sace-sync-", ScratchKind::Sync),
    ("sace-slice-", ScratchKind::Slice),
];

/// `w-<8 hex>-p<pid>-s<index>`: a `sace-server` test slot's synced workspace directly under a
/// warm `CARGO_TARGET_DIR` ([`slot_workspace_name`]).
const SLOT_WORKSPACE_PREFIX: &str = "w-";

/// The pre-#282 `workspace-<repo key>-p<pid>-slot-<index>` slot workspace name.
const LEGACY_SLOT_WORKSPACE_PREFIX: &str = "workspace-";

/// Hex digits of the owner hash in a [`slot_workspace_name`].
const SLOT_OWNER_HASH_LEN: usize = 8;

const BYTES_PER_GB: u64 = 1024 * 1024 * 1024;

/// What kind of SACE scratch directory an entry is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ScratchKind {
    /// `<temp>/sace-test-target/<hash>-p<pid>`.
    TargetDir,
    /// `<temp>/sace-run-tests-<pid>-<seq>`.
    RunTests,
    /// `<temp>/sace-exportpr-<pid>-<seq>` (or `sace-export-pr-<pid>-<seq>`).
    ExportPr,
    /// `<temp>/sace-sync-<pid>-<seq>`.
    Sync,
    /// `<temp>/sace-slice-<pid>-<seq>`.
    Slice,
    /// `<warm target>/w-<8 hex>-p<pid>-s<index>` (or the legacy
    /// `workspace-<repo key>-p<pid>-slot-<index>`).
    SlotWorkspace,
    /// `<warm target>/.st-<pid>-<seq>`: a cold slot sync's staging copy (or the legacy
    /// `.workspace-<repo key>-p<pid>-slot-<index>.staging-<pid>-<seq>`).
    SlotStaging,
}

/// Why a directory was removed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RemovalReason {
    /// Its owner PID is definitely no longer running.
    DeadOwner,
    /// This process removed its own target dirs on a graceful exit.
    OwnerExit,
}

/// Result of the portable `sace-host` PID probe (`Unknown` must be treated like `Alive`).
pub use sace_host::PidLiveness;

/// Decides whether a PID is running. [`SystemPidProbe`] asks the OS; tests inject fakes.
pub trait PidProbe {
    fn liveness(&self, pid: u32) -> PidLiveness;
}

/// The OS probe ([`sace_host::pid_liveness`]: `/proc/<pid>` on Linux, `ps -p` on other Unixes,
/// `tasklist` on Windows).
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemPidProbe;

impl PidProbe for SystemPidProbe {
    fn liveness(&self, pid: u32) -> PidLiveness {
        probe_pid(pid)
    }
}

/// Tunables of one sweep.
#[derive(Clone, Debug)]
pub struct ScratchSweepConfig {
    /// Wall-clock "now" the directory mtimes are compared against (injected: never read here).
    pub now: SystemTime,
    /// Minimum age (TTL) of a dead owner's `run_tests` / `export_pr` scratch dir before removal.
    pub max_age: Duration,
    /// Optional `<temp>/sace-test-target` size cap (`SACE_TARGET_CACHE_MAX_GB`).
    pub target_cache_max_bytes: Option<u64>,
    /// This process: its directories are never swept.
    pub self_pid: u32,
    /// Warm `CARGO_TARGET_DIR`s shared across processes (`SACE_CARGO_TARGET_DIR`,
    /// `SACE_TEST_TARGET_DIR`), swept for dead owners' `workspace-*-p<pid>-slot-<n>` dirs.
    pub workspace_roots: Vec<PathBuf>,
}

impl ScratchSweepConfig {
    /// Defaults: `max_age` 3600 s, no size cap, this process's PID.
    pub fn new(now: SystemTime) -> Self {
        Self {
            now,
            max_age: Duration::from_secs(DEFAULT_MAX_AGE_SECS),
            target_cache_max_bytes: None,
            self_pid: std::process::id(),
            workspace_roots: Vec::new(),
        }
    }

    /// [`Self::new`] overridden by `SACE_SCRATCH_MAX_AGE_SECS` and `SACE_TARGET_CACHE_MAX_GB`
    /// (`0` or unparsable = no cap).
    pub fn from_env(now: SystemTime) -> Self {
        let mut config = Self::new(now);
        if let Some(secs) = env_u64("SACE_SCRATCH_MAX_AGE_SECS") {
            config.max_age = Duration::from_secs(secs);
        }
        config.target_cache_max_bytes = env_u64("SACE_TARGET_CACHE_MAX_GB")
            .filter(|gb| *gb > 0)
            .map(|gb| gb.saturating_mul(BYTES_PER_GB));
        config.workspace_roots = ["SACE_CARGO_TARGET_DIR", "SACE_TEST_TARGET_DIR"]
            .into_iter()
            .filter_map(std::env::var_os)
            .filter(|raw| !raw.is_empty())
            .map(PathBuf::from)
            .filter(|dir| dir.is_absolute())
            .collect();
        config
    }
}

/// One removed directory.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct RemovedScratch {
    pub path: String,
    pub kind: ScratchKind,
    pub reason: RemovalReason,
    /// Apparent size (sum of file lengths, symlinks not followed) before removal.
    pub bytes: u64,
}

/// What one sweep did.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct ScratchSweepReport {
    pub removed: Vec<RemovedScratch>,
    pub reclaimed_bytes: u64,
    /// SACE-named directories left in place (live / unverifiable / own owner, or too young).
    pub kept: usize,
    /// Size of the target dirs still present, measured only when a size cap is configured.
    pub target_cache_bytes: Option<u64>,
    pub warnings: Vec<String>,
    pub errors: Vec<String>,
    /// The sweep stopped early because its cancel flag was raised.
    pub cancelled: bool,
}

impl ScratchSweepReport {
    /// Fold `other` (a sweep of another root) into this report.
    pub fn merge(&mut self, other: Self) {
        self.removed.extend(other.removed);
        self.reclaimed_bytes = self.reclaimed_bytes.saturating_add(other.reclaimed_bytes);
        self.kept += other.kept;
        self.target_cache_bytes = match (self.target_cache_bytes, other.target_cache_bytes) {
            (Some(a), Some(b)) => Some(a.saturating_add(b)),
            (a, b) => a.or(b),
        };
        self.warnings.extend(other.warnings);
        self.errors.extend(other.errors);
        self.cancelled |= other.cancelled;
    }

    /// One-line human summary for logs.
    pub fn summary(&self) -> String {
        format!(
            "removed {} dir(s), reclaimed {} MiB, kept {}, {} warning(s), {} error(s){}",
            self.removed.len(),
            self.reclaimed_bytes / (1024 * 1024),
            self.kept,
            self.warnings.len(),
            self.errors.len(),
            if self.cancelled { " (cancelled)" } else { "" },
        )
    }

    /// The report as JSON (the `scratch` section of `gc_sweep`).
    pub fn to_json(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }

    /// Measure `path`, re-check `still_reclaimable` right before deleting (measuring a large tree
    /// takes a while and its owner PID may be reused meanwhile), then remove it and record the
    /// outcome. `true` when the directory is gone.
    fn remove(
        &mut self,
        kind: ScratchKind,
        path: &Path,
        reason: RemovalReason,
        still_reclaimable: impl FnOnce() -> bool,
    ) -> bool {
        let bytes = tree_size(path);
        if !still_reclaimable() {
            return false;
        }
        match remove_dir_all_forced(path) {
            Ok(()) => {
                self.reclaimed_bytes = self.reclaimed_bytes.saturating_add(bytes);
                self.removed.push(RemovedScratch {
                    path: path.display().to_string(),
                    kind,
                    reason,
                    bytes,
                });
                true
            }
            Err(error) => {
                self.errors
                    .push(format!("remove {}: {error}", path.display()));
                false
            }
        }
    }
}

/// A server's opt-in to sweeping `temp_dir` on every `gc_sweep` tool call (the `scratch`
/// section of its reply), held by the [`crate::McpServer`] instance
/// ([`crate::McpServer::with_scratch_gc`]). Off by default so embedded and test servers never
/// touch the shared temp dir; `sace-server serve` turns it on for its repos.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScratchGcConfig {
    temp_dir: PathBuf,
    extra_roots: Vec<PathBuf>,
}

impl ScratchGcConfig {
    /// Sweep `temp_dir` (normally [`std::env::temp_dir`]).
    pub fn new(temp_dir: PathBuf) -> Self {
        Self {
            temp_dir,
            extra_roots: Vec::new(),
        }
    }

    /// Also sweep `root` (e.g. a short `SACE_SCRATCH_ROOT`, issue #282); a root already swept is
    /// ignored.
    #[must_use]
    pub fn with_extra_root(mut self, root: PathBuf) -> Self {
        if root != self.temp_dir && !self.extra_roots.contains(&root) {
            self.extra_roots.push(root);
        }
        self
    }

    /// The swept temp dir.
    pub fn temp_dir(&self) -> &Path {
        &self.temp_dir
    }

    /// Every swept root: the temp dir, then each extra root.
    pub fn roots(&self) -> impl Iterator<Item = &Path> {
        std::iter::once(self.temp_dir.as_path())
            .chain(self.extra_roots.iter().map(PathBuf::as_path))
    }

    /// One sweep of every root at wall-clock `now` with the environment's tunables
    /// ([`ScratchSweepConfig::from_env`]) and the OS PID probe.
    pub fn sweep(&self, now: SystemTime) -> ScratchSweepReport {
        let config = ScratchSweepConfig::from_env(now);
        let mut report = ScratchSweepReport::default();
        for root in self.roots() {
            report.merge(sweep_stale_scratch(root, &config));
        }
        report
    }
}

/// The scratch roots a server sweeps: [`crate::test_runner::scratch_base_dir`] (where
/// `run_tests` writes) and the system temp dir (where `sace-git` stages and pre-#282 processes
/// wrote), deduplicated, temp dir first.
#[must_use]
pub fn default_scratch_gc_config() -> ScratchGcConfig {
    ScratchGcConfig::new(std::env::temp_dir())
        .with_extra_root(crate::test_runner::scratch_base_dir())
}

/// Reap orphaned SACE scratch and Cargo target directories directly under `temp_dir`, with the
/// OS PID probe and no cancellation. See the module docs for the safety rules.
pub fn sweep_stale_scratch(temp_dir: &Path, config: &ScratchSweepConfig) -> ScratchSweepReport {
    sweep_stale_scratch_with(temp_dir, config, &SystemPidProbe, &AtomicBool::new(false))
}

/// [`sweep_stale_scratch`] with an injected `probe` and a `cancel` flag checked before each entry
/// (so a graceful shutdown never waits for more than one in-flight removal).
pub fn sweep_stale_scratch_with(
    temp_dir: &Path,
    config: &ScratchSweepConfig,
    probe: &dyn PidProbe,
    cancel: &AtomicBool,
) -> ScratchSweepReport {
    let mut report = ScratchSweepReport::default();
    for (name, path) in sorted_entries(temp_dir, &mut report) {
        if cancel.load(Ordering::Relaxed) {
            report.cancelled = true;
            return report;
        }
        let Some((kind, pid)) = classify_scratch(&name) else {
            continue;
        };
        let Some(age) = directory_age(&path, config.now) else {
            continue;
        };
        // Liveness is probed before measuring and again right before the removal; `Alive` and
        // `Unknown` always keep the directory.
        let reap = pid != config.self_pid
            && age >= config.max_age
            && probe.liveness(pid) == PidLiveness::Dead;
        let still_dead = || probe.liveness(pid) == PidLiveness::Dead;
        if !(reap && report.remove(kind, &path, RemovalReason::DeadOwner, still_dead)) {
            report.kept += 1;
        }
    }
    for target_root in TARGET_ROOTS {
        sweep_target_root(
            &temp_dir.join(target_root),
            config,
            probe,
            cancel,
            &mut report,
        );
    }
    for root in &config.workspace_roots {
        sweep_slot_workspaces(root, config, probe, cancel, &mut report);
    }
    report
}

/// Dead owners' slot workspaces ([`parse_slot_workspace_pid`]) and cold-sync staging copies
/// ([`parse_slot_staging_pid`]) directly under the shared warm target `root` (the per-slot
/// `slot-<n>` target dirs there are shared and warm: never touched).
fn sweep_slot_workspaces(
    root: &Path,
    config: &ScratchSweepConfig,
    probe: &dyn PidProbe,
    cancel: &AtomicBool,
    report: &mut ScratchSweepReport,
) {
    if !is_real_dir(root) {
        return;
    }
    for (name, path) in sorted_entries(root, report) {
        if cancel.load(Ordering::Relaxed) {
            report.cancelled = true;
            return;
        }
        let Some((kind, pid)) = parse_slot_workspace_pid(&name)
            .map(|pid| (ScratchKind::SlotWorkspace, pid))
            .or_else(|| parse_slot_staging_pid(&name).map(|pid| (ScratchKind::SlotStaging, pid)))
        else {
            continue;
        };
        if !is_real_dir(&path) {
            continue;
        }
        let reap = pid != config.self_pid && probe.liveness(pid) == PidLiveness::Dead;
        let still_dead = || probe.liveness(pid) == PidLiveness::Dead;
        if !(reap && report.remove(kind, &path, RemovalReason::DeadOwner, still_dead)) {
            report.kept += 1;
        }
    }
}

/// Remove this process's (`pid`) own `<temp_dir>/sace-t/*-p<pid>` (and legacy
/// `sace-test-target/*-p<pid>`) dirs: the graceful shutdown hook. Never touches another PID's
/// directory.
pub fn cleanup_own_targets(temp_dir: &Path, pid: u32) -> ScratchSweepReport {
    let mut report = ScratchSweepReport::default();
    for target_root in TARGET_ROOTS {
        let root = temp_dir.join(target_root);
        if !is_real_dir(&root) {
            continue;
        }
        for (name, path) in sorted_entries(&root, &mut report) {
            if parse_target_pid(&name) == Some(pid) && is_real_dir(&path) {
                report.remove(
                    ScratchKind::TargetDir,
                    &path,
                    RemovalReason::OwnerExit,
                    || true,
                );
            }
        }
    }
    report
}

/// `fs::remove_dir_all`, retried once after making the whole tree owner-writable (never following
/// symlinks) so read-only build artifacts (Go / Swift / Cargo caches) cannot wedge it. A path that
/// is already gone counts as removed.
pub fn remove_dir_all_forced(path: &Path) -> io::Result<()> {
    match fs::remove_dir_all(path) {
        Ok(()) => return Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(_) => {}
    }
    make_tree_writable(path);
    match fs::remove_dir_all(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

/// Liveness of `pid` on this host ([`sace_host::pid_liveness`]). `0` is never a real owner
/// (`Unknown`); this process is `Alive`.
pub fn probe_pid(pid: u32) -> PidLiveness {
    sace_host::pid_liveness(pid)
}

/// `<hash>-p<pid>` where `<hash>` is exactly 8 (`per_process_target_dir`) or 16 (its pre-#282
/// spelling) lowercase hex digits.
pub fn parse_target_pid(name: &str) -> Option<u32> {
    let (hash, pid) = name.split_once("-p")?;
    if matches!(hash.len(), 8 | 16) && is_lower_hex(hash) {
        parse_pid(pid)
    } else {
        None
    }
}

/// The kind and owner PID of a top-level temp-dir entry, for exact SACE scratch names only.
pub fn classify_scratch(name: &str) -> Option<(ScratchKind, u32)> {
    SCRATCH_PREFIXES.iter().find_map(|(prefix, kind)| {
        let pid = parse_pid_seq(name.strip_prefix(prefix)?)?;
        Some((*kind, pid))
    })
}

/// The workspace directory name of test slot `index` of workspace `owner` (a repo id plus its
/// pool id) in process `pid`: `w-<sha256(owner)[..8]>-p<pid>-s<index>`. Compact (issue #282) yet
/// collision-resistant across the few owners one process holds, and the PID stays extractable
/// ([`parse_slot_workspace_pid`]) so a dead process's workspaces are reaped.
#[must_use]
pub fn slot_workspace_name(owner: &str, pid: u32, index: usize) -> String {
    let hash = sace_model::sha256_hex(owner.as_bytes());
    let short = hash.get(..SLOT_OWNER_HASH_LEN).unwrap_or(hash.as_str());
    format!("{SLOT_WORKSPACE_PREFIX}{short}-p{pid}-s{index}")
}

/// The owner PID of a slot workspace name: the compact `w-<8 hex>-p<pid>-s<index>`
/// ([`slot_workspace_name`]) or the legacy `workspace-<repo key>-p<pid>-slot-<index>`
/// (`<repo key>` non-empty and percent-encoded, so the LAST `-p` before `-slot-` is the PID's).
/// `<pid>` and `<index>` are all-digit.
pub fn parse_slot_workspace_pid(name: &str) -> Option<u32> {
    if let Some(rest) = name.strip_prefix(SLOT_WORKSPACE_PREFIX) {
        let (hash, rest) = rest.split_once("-p")?;
        let (pid, index) = rest.split_once("-s")?;
        let is_hash = hash.len() == SLOT_OWNER_HASH_LEN && is_lower_hex(hash);
        return if is_hash && all_digits(index) {
            parse_pid(pid)
        } else {
            None
        };
    }
    let rest = name.strip_prefix(LEGACY_SLOT_WORKSPACE_PREFIX)?;
    let (owner, index) = rest.rsplit_once("-slot-")?;
    if !all_digits(index) {
        return None;
    }
    let (key, pid) = owner.rsplit_once("-p")?;
    if key.is_empty() { None } else { parse_pid(pid) }
}

/// The owner PID of a cold slot sync's staging sibling: the compact `.st-<pid>-<seq>`
/// ([`crate::test_runner::SLOT_STAGING_PREFIX`]) or the legacy
/// `.<slot workspace name>.staging-<pid>-<seq>` (the PID after `.staging-` is the creator's).
pub fn parse_slot_staging_pid(name: &str) -> Option<u32> {
    if let Some(rest) = name
        .strip_prefix(crate::test_runner::SLOT_STAGING_PREFIX)
        .and_then(|rest| rest.strip_prefix('-'))
    {
        return parse_pid_seq(rest);
    }
    let (workspace, rest) = name.strip_prefix('.')?.rsplit_once(".staging-")?;
    parse_slot_workspace_pid(workspace)?;
    parse_pid_seq(rest)
}

fn is_lower_hex(text: &str) -> bool {
    text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Dead-owner target dirs under `root`, then the (reporting-only) size cap over the survivors.
fn sweep_target_root(
    root: &Path,
    config: &ScratchSweepConfig,
    probe: &dyn PidProbe,
    cancel: &AtomicBool,
    report: &mut ScratchSweepReport,
) {
    if !is_real_dir(root) {
        return;
    }
    let mut remaining = Vec::new();
    for (name, path) in sorted_entries(root, report) {
        if cancel.load(Ordering::Relaxed) {
            report.cancelled = true;
            return;
        }
        let Some(pid) = parse_target_pid(&name) else {
            continue;
        };
        if !is_real_dir(&path) {
            continue;
        }
        let reap = pid != config.self_pid && probe.liveness(pid) == PidLiveness::Dead;
        let still_dead = || probe.liveness(pid) == PidLiveness::Dead;
        let kind = ScratchKind::TargetDir;
        if !(reap && report.remove(kind, &path, RemovalReason::DeadOwner, still_dead)) {
            report.kept += 1;
            remaining.push(path);
        }
    }
    if let Some(cap) = config.target_cache_max_bytes {
        // Dead owners' dirs (the only evictable ones) are already gone, oldest or not: what is
        // left belongs to live or unverifiable processes and is never evicted for size.
        let total = remaining
            .iter()
            .map(|path| tree_size(path))
            .fold(0_u64, u64::saturating_add);
        report.target_cache_bytes = Some(total);
        if total > cap {
            report.warnings.push(format!(
                "{} holds {total} bytes, over the SACE_TARGET_CACHE_MAX_GB cap of {cap} bytes, but \
                 every remaining target dir belongs to a live (or unverifiable) process",
                root.display()
            ));
        }
    }
}

/// `<pid>-<seq>`, both all-digit.
fn parse_pid_seq(rest: &str) -> Option<u32> {
    let (pid, seq) = rest.split_once('-')?;
    if all_digits(seq) {
        parse_pid(pid)
    } else {
        None
    }
}

fn parse_pid(digits: &str) -> Option<u32> {
    if all_digits(digits) {
        digits.parse().ok().filter(|pid| *pid > 0)
    } else {
        None
    }
}

fn all_digits(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit())
}

fn env_u64(name: &str) -> Option<u64> {
    std::env::var(name).ok()?.trim().parse().ok()
}

/// `(file name, path)` of every UTF-8-named entry of `dir`, sorted by name. A missing `dir` is
/// empty; any other read error is recorded.
fn sorted_entries(dir: &Path, report: &mut ScratchSweepReport) -> Vec<(String, PathBuf)> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Vec::new(),
        Err(error) => {
            report
                .errors
                .push(format!("read {}: {error}", dir.display()));
            return Vec::new();
        }
    };
    let mut named: Vec<(String, PathBuf)> = entries
        .filter_map(Result::ok)
        .filter_map(|entry| Some((entry.file_name().into_string().ok()?, entry.path())))
        .collect();
    named.sort();
    named
}

/// A real directory (a symlink to one is not).
fn is_real_dir(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir())
}

/// Age of the real directory `path` at `now` (zero for a future or unreadable mtime); `None` when
/// `path` is not a real directory.
fn directory_age(path: &Path, now: SystemTime) -> Option<Duration> {
    let meta = fs::symlink_metadata(path).ok()?;
    if !meta.is_dir() {
        return None;
    }
    Some(
        meta.modified()
            .ok()
            .and_then(|modified| now.duration_since(modified).ok())
            .unwrap_or(Duration::ZERO),
    )
}

/// Paths of `dir`'s entries (empty when unreadable).
fn child_paths(dir: &Path) -> Vec<PathBuf> {
    fs::read_dir(dir)
        .map(|entries| {
            entries
                .filter_map(Result::ok)
                .map(|entry| entry.path())
                .collect()
        })
        .unwrap_or_default()
}

/// Sum of file lengths under `root`, never following symlinks.
pub(crate) fn tree_size(root: &Path) -> u64 {
    let mut total = 0_u64;
    let mut stack = vec![root.to_path_buf()];
    while let Some(path) = stack.pop() {
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.is_dir() {
            stack.extend(child_paths(&path));
        } else {
            total = total.saturating_add(meta.len());
        }
    }
    total
}

/// Make every directory and file under `root` owner-writable (directories also readable and
/// searchable), skipping symlinks so nothing outside the tree is ever chmod-ed.
fn make_tree_writable(root: &Path) {
    let mut stack = vec![root.to_path_buf()];
    while let Some(path) = stack.pop() {
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        platform::make_writable(&path, &meta);
        if meta.is_dir() {
            stack.extend(child_paths(&path));
        }
    }
}

/// Platform-specific permission fix-ups (one item per platform).
mod platform {
    use std::fs;
    use std::path::Path;

    #[cfg(unix)]
    pub(super) fn make_writable(path: &Path, meta: &fs::Metadata) {
        use std::os::unix::fs::PermissionsExt;
        let mode = meta.permissions().mode();
        let wanted = if meta.is_dir() {
            mode | 0o700
        } else {
            mode | 0o200
        };
        if wanted != mode {
            // Best effort: a failure surfaces as the retried removal's error.
            let _best_effort = fs::set_permissions(path, fs::Permissions::from_mode(wanted));
        }
    }

    #[cfg(not(unix))]
    #[expect(
        clippy::permissions_set_readonly_false,
        reason = "no mode bits here: clearing the read-only attribute of an entry of a tree that is \
                  about to be deleted is exactly the intent"
    )]
    pub(super) fn make_writable(path: &Path, meta: &fs::Metadata) {
        let mut permissions = meta.permissions();
        if permissions.readonly() {
            permissions.set_readonly(false);
            let _best_effort = fs::set_permissions(path, permissions);
        }
    }
}

/// Reap dead-PID `<base>/sace-t/*-p<dead_pid>` (and legacy `sace-test-target/*-p<dead_pid>`)
/// target directories under `base` using the OS PID probe (issue #301).
#[must_use]
pub fn reap_dead_targets_in(base: &Path) -> ScratchSweepReport {
    reap_dead_targets_with(base, std::process::id(), &SystemPidProbe)
}

/// [`reap_dead_targets_in`] with an injected `self_pid` and [`PidProbe`] for deterministic tests.
#[must_use]
pub fn reap_dead_targets_with(
    base: &Path,
    self_pid: u32,
    probe: &dyn PidProbe,
) -> ScratchSweepReport {
    let mut config = ScratchSweepConfig::new(std::time::UNIX_EPOCH);
    config.self_pid = self_pid;
    let cancel = AtomicBool::new(false);
    let mut report = ScratchSweepReport::default();
    for target_root in TARGET_ROOTS {
        sweep_target_root(
            &base.join(target_root),
            &config,
            probe,
            &cancel,
            &mut report,
        );
    }
    report
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::process::Stdio;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::time::{Duration, SystemTime};

    use super::{
        LEGACY_TARGET_ROOT, PidLiveness, PidProbe, RemovalReason, SCRATCH_PREFIXES,
        ScratchGcConfig, ScratchKind, ScratchSweepConfig, ScratchSweepReport, TARGET_ROOT,
        classify_scratch, cleanup_own_targets, parse_slot_staging_pid, parse_slot_workspace_pid,
        parse_target_pid, probe_pid, remove_dir_all_forced, slot_workspace_name,
        sweep_stale_scratch, sweep_stale_scratch_with,
    };

    const DEAD: u32 = 999_999;
    const ALIVE: u32 = 4_242;
    const UNKNOWN: u32 = 4_343;
    const HASH: &str = "0123456789abcdef";
    const PAYLOAD: &[u8] = b"0123456789";
    const HOUR: Duration = Duration::from_hours(1);

    /// A fake `<temp>` root (NEVER the real temp dir's SACE entries), removed on drop.
    struct FakeTemp(PathBuf);

    impl FakeTemp {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let root = std::env::temp_dir().join(format!(
                "sace-scratch-gc-unit-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&root).unwrap();
            Self(root)
        }

        /// `<root>/<rel>/` holding a 10-byte payload file.
        fn dir(&self, rel: &str) -> PathBuf {
            let dir = self.0.join(rel);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("payload.bin"), PAYLOAD).unwrap();
            dir
        }

        fn target(&self, pid: u32) -> PathBuf {
            self.dir(&format!("{TARGET_ROOT}/{HASH}-p{pid}"))
        }

        /// The filesystem's "now": the mtime of a file written after every fixture entry.
        fn clock(&self) -> SystemTime {
            let marker = self.0.join("clock-marker");
            fs::write(&marker, b"").unwrap();
            fs::metadata(&marker).unwrap().modified().unwrap()
        }

        fn sweep(&self, now: SystemTime, probe: &FakeProbe) -> ScratchSweepReport {
            sweep_stale_scratch_with(&self.0, &config(now), probe, &AtomicBool::new(false))
        }
    }

    impl Drop for FakeTemp {
        fn drop(&mut self) {
            let _cleanup = remove_dir_all_forced(&self.0);
        }
    }

    /// Fixed answers; any other PID is `Unknown`.
    struct FakeProbe(BTreeMap<u32, PidLiveness>);

    impl PidProbe for FakeProbe {
        fn liveness(&self, pid: u32) -> PidLiveness {
            self.0.get(&pid).copied().unwrap_or(PidLiveness::Unknown)
        }
    }

    fn standard_probe() -> FakeProbe {
        FakeProbe(BTreeMap::from([
            (DEAD, PidLiveness::Dead),
            (ALIVE, PidLiveness::Alive),
            (UNKNOWN, PidLiveness::Unknown),
        ]))
    }

    fn config(now: SystemTime) -> ScratchSweepConfig {
        let mut config = ScratchSweepConfig::new(now);
        config.max_age = HOUR;
        config
    }

    fn make_read_only(path: &Path) {
        let mut permissions = fs::metadata(path).unwrap().permissions();
        permissions.set_readonly(true);
        fs::set_permissions(path, permissions).unwrap();
    }

    #[test]
    fn names_are_parsed_strictly() {
        assert_eq!(parse_target_pid("0123456789abcdef-p42"), Some(42));
        assert_eq!(parse_target_pid("0123456789abcdef-p1"), Some(1));
        assert_eq!(parse_target_pid("0123456789abcdef-p12"), Some(12));
        for bad in [
            "0123456789ABCDEF-p42",
            "0123456789abcde-p42",
            "0123456789abcdef0-p42",
            "0123456789abcdef-p",
            "0123456789abcdef-p42x",
            "0123456789abcdef-p-1",
            "0123456789abcdef-p0",
            "0123456789abcdef-p42-p3",
            "0123456789abcdef-p99999999999",
            "0123456789abcdef_p42",
            "zzzzzzzzzzzzzzzz-p42",
        ] {
            assert_eq!(parse_target_pid(bad), None, "{bad}");
        }
        assert_eq!(
            classify_scratch("sace-run-tests-12-3"),
            Some((ScratchKind::RunTests, 12))
        );
        assert_eq!(
            classify_scratch("sace-exportpr-12-0"),
            Some((ScratchKind::ExportPr, 12))
        );
        assert_eq!(
            classify_scratch("sace-export-pr-7-1"),
            Some((ScratchKind::ExportPr, 7))
        );
        for bad in [
            "sace-run-tests-stable-slots",
            "sace-run-tests-12",
            "sace-run-tests-12-",
            "sace-run-tests-x-1",
            "sace-run-tests-12-3-4",
            "sace-run-tests--1",
            "sace-run-tests-0-1",
            "sace-exportpr-12",
            "sace-syncgit-12-0",
            "sace-test-target",
            "other",
        ] {
            assert_eq!(classify_scratch(bad), None, "{bad}");
        }
    }

    #[test]
    fn dead_owner_target_dir_with_read_only_tree_is_removed() {
        let temp = FakeTemp::new();
        let dead = temp.target(DEAD);
        let nested = dead.join("deps").join("read-only");
        fs::create_dir_all(&nested).unwrap();
        fs::write(nested.join("artifact.rlib"), b"abc").unwrap();
        make_read_only(&nested.join("artifact.rlib"));
        make_read_only(&nested);
        make_read_only(&dead.join("payload.bin"));

        let report = temp.sweep(temp.clock(), &standard_probe());

        assert!(!dead.exists(), "{report:?}");
        assert!(report.errors.is_empty(), "{report:?}");
        assert_eq!(report.removed.len(), 1);
        assert_eq!(report.removed[0].kind, ScratchKind::TargetDir);
        assert_eq!(report.removed[0].reason, RemovalReason::DeadOwner);
        assert_eq!(report.reclaimed_bytes, 13);
        assert!(
            temp.0.join(TARGET_ROOT).is_dir(),
            "only the entry is removed"
        );
    }

    #[test]
    fn every_scratch_prefix_is_classified_by_the_one_table() {
        for (prefix, kind) in SCRATCH_PREFIXES {
            assert_eq!(classify_scratch(&format!("{prefix}12-3")), Some((kind, 12)));
            assert_eq!(classify_scratch(&format!("{prefix}12")), None);
        }
        assert_eq!(
            classify_scratch("sace-sync-7-0"),
            Some((ScratchKind::Sync, 7))
        );
        assert_eq!(
            classify_scratch("sace-slice-7-0"),
            Some((ScratchKind::Slice, 7))
        );
        assert_eq!(classify_scratch("sace-syncgit-7-0"), None);
        assert_eq!(parse_slot_workspace_pid("workspace-r-p42-slot-0"), Some(42));
        assert_eq!(
            parse_slot_workspace_pid("workspace-my%2Drepo-p1-p42-slot-13"),
            Some(42)
        );
        for bad in [
            "workspace--p42-slot-0",
            "workspace-r-p42-slot-",
            "workspace-r-p42-slot-x",
            "workspace-r-p0-slot-1",
            "workspace-r-42-slot-1",
            "workspaces-r-p42-slot-1",
            "slot-3",
        ] {
            assert_eq!(parse_slot_workspace_pid(bad), None, "{bad}");
        }
    }

    #[test]
    fn dead_owners_slot_workspaces_under_warm_roots_are_reaped() {
        let temp = FakeTemp::new();
        let warm = temp.0.join("warm");
        let dead = temp.dir(&format!("warm/workspace-repo-p{DEAD}-slot-0"));
        let alive = temp.dir(&format!("warm/workspace-repo-p{ALIVE}-slot-0"));
        let shared_target = temp.dir("warm/slot-0");
        let sync = temp.dir(&format!("sace-sync-{DEAD}-1"));
        let slice = temp.dir(&format!("sace-slice-{DEAD}-2"));
        let mut config = config(temp.clock() + HOUR * 2);
        config.workspace_roots = vec![warm];

        let report =
            sweep_stale_scratch_with(&temp.0, &config, &standard_probe(), &AtomicBool::new(false));

        assert!(!dead.exists(), "{report:?}");
        assert!(!sync.exists(), "{report:?}");
        assert!(!slice.exists(), "{report:?}");
        assert!(alive.join("payload.bin").is_file());
        assert!(shared_target.join("payload.bin").is_file());
        let kinds: Vec<ScratchKind> = report.removed.iter().map(|r| r.kind).collect();
        assert!(kinds.contains(&ScratchKind::SlotWorkspace), "{kinds:?}");
        assert!(kinds.contains(&ScratchKind::Sync), "{kinds:?}");
        assert!(kinds.contains(&ScratchKind::Slice), "{kinds:?}");
    }

    #[test]
    fn compact_and_legacy_slot_and_target_names_are_parsed_strictly() {
        // Compact (#282) and legacy target dir names.
        assert_eq!(parse_target_pid("01234567-p42"), Some(42));
        assert_eq!(parse_target_pid("0123456789abcdef-p42"), Some(42));
        for bad in [
            "0123456-p42",
            "012345678-p42",
            "0123456G-p42",
            "01234567-p0",
        ] {
            assert_eq!(parse_target_pid(bad), None, "{bad}");
        }
        // Compact slot workspaces round-trip their PID; the name stays short.
        let name = slot_workspace_name("my-repo-pool-3", 4_242, 1);
        assert_eq!(parse_slot_workspace_pid(&name), Some(4_242), "{name}");
        assert!(
            name.starts_with("w-") && name.ends_with("-p4242-s1"),
            "{name}"
        );
        assert!(name.len() <= 2 + 8 + 2 + 10 + 2 + 3, "{name}");
        assert_ne!(name, slot_workspace_name("other-pool-3", 4_242, 1));
        assert_ne!(name, slot_workspace_name("my-repo-pool-3", 4_242, 2));
        assert_ne!(name, slot_workspace_name("my-repo-pool-3", 4_243, 1));
        for bad in [
            "w-0123456-p42-s0",
            "w-0123456789-p42-s0",
            "w-0123456Z-p42-s0",
            "w-01234567-p42-s",
            "w-01234567-p42-sx",
            "w-01234567-p0-s1",
            "w-01234567-42-s1",
            "w-01234567-p42-slot-1",
        ] {
            assert_eq!(parse_slot_workspace_pid(bad), None, "{bad}");
        }
        // Compact and legacy staging siblings.
        assert_eq!(parse_slot_staging_pid(".st-42-7"), Some(42));
        assert_eq!(
            parse_slot_staging_pid(".workspace-repo-pool-1-p9-slot-0.staging-42-7"),
            Some(42)
        );
        for bad in [
            ".st-42",
            ".st-0-1",
            ".st-x-1",
            ".st42-1",
            "st-42-1",
            ".workspace-repo-p9-slot-0.staging-42",
            ".other.staging-42-7",
            ".fingerprint",
        ] {
            assert_eq!(parse_slot_staging_pid(bad), None, "{bad}");
        }
    }

    #[test]
    fn compact_and_legacy_target_roots_and_slot_dirs_are_both_reaped() {
        let temp = FakeTemp::new();
        let compact = temp.dir(&format!("{TARGET_ROOT}/01234567-p{DEAD}"));
        let legacy = temp.dir(&format!("{LEGACY_TARGET_ROOT}/{HASH}-p{DEAD}"));
        let compact_alive = temp.dir(&format!("{TARGET_ROOT}/01234567-p{ALIVE}"));
        let warm = temp.0.join("warm");
        let workspace = slot_workspace_name("repo-pool-1", DEAD, 0);
        let compact_ws = temp.dir(&format!("warm/{workspace}"));
        let legacy_ws = temp.dir(&format!("warm/workspace-repo-pool-1-p{DEAD}-slot-0"));
        let compact_staging = temp.dir(&format!("warm/.st-{DEAD}-3"));
        let legacy_staging = temp.dir(&format!(
            "warm/.workspace-repo-pool-1-p{DEAD}-slot-0.staging-{DEAD}-4"
        ));
        let live_staging = temp.dir(&format!("warm/.st-{ALIVE}-3"));
        let mut config = config(temp.clock() + HOUR * 2);
        config.workspace_roots = vec![warm];

        let report =
            sweep_stale_scratch_with(&temp.0, &config, &standard_probe(), &AtomicBool::new(false));

        for gone in [
            &compact,
            &legacy,
            &compact_ws,
            &legacy_ws,
            &compact_staging,
            &legacy_staging,
        ] {
            assert!(!gone.exists(), "{}: {report:?}", gone.display());
        }
        assert!(compact_alive.join("payload.bin").is_file());
        assert!(live_staging.join("payload.bin").is_file());
        let count = |kind| report.removed.iter().filter(|r| r.kind == kind).count();
        assert_eq!(count(ScratchKind::TargetDir), 2, "{report:?}");
        assert_eq!(count(ScratchKind::SlotWorkspace), 2, "{report:?}");
        assert_eq!(count(ScratchKind::SlotStaging), 2, "{report:?}");
    }

    #[test]
    fn cleanup_own_targets_covers_compact_and_legacy_roots() {
        let temp = FakeTemp::new();
        let compact = temp.dir(&format!("{TARGET_ROOT}/01234567-p7"));
        let legacy = temp.dir(&format!("{LEGACY_TARGET_ROOT}/{HASH}-p7"));
        let other = temp.dir(&format!("{TARGET_ROOT}/01234567-p8"));

        let report = cleanup_own_targets(&temp.0, 7);

        assert!(!compact.exists() && !legacy.exists(), "{report:?}");
        assert!(other.is_dir());
        assert_eq!(report.removed.len(), 2);
    }

    #[test]
    fn scratch_gc_config_sweeps_every_extra_root_once() {
        let temp = FakeTemp::new();
        let short = FakeTemp::new();
        let gc = ScratchGcConfig::new(temp.0.clone())
            .with_extra_root(short.0.clone())
            .with_extra_root(short.0.clone())
            .with_extra_root(temp.0.clone());
        let roots: Vec<&Path> = gc.roots().collect();
        assert_eq!(roots, [temp.0.as_path(), short.0.as_path()]);
        let mut merged = ScratchSweepReport::default();
        merged.merge(ScratchSweepReport {
            kept: 2,
            reclaimed_bytes: 5,
            target_cache_bytes: Some(3),
            ..ScratchSweepReport::default()
        });
        merged.merge(ScratchSweepReport {
            kept: 1,
            reclaimed_bytes: 7,
            target_cache_bytes: Some(4),
            cancelled: true,
            ..ScratchSweepReport::default()
        });
        assert_eq!(
            (
                merged.kept,
                merged.reclaimed_bytes,
                merged.target_cache_bytes
            ),
            (3, 12, Some(7))
        );
        assert!(merged.cancelled);
    }

    #[test]
    fn scratch_gc_config_is_instance_state() {
        let temp = FakeTemp::new();
        let gc = ScratchGcConfig::new(temp.0.clone());
        assert_eq!(gc.temp_dir(), temp.0.as_path());
        let report = gc.sweep(temp.clock());
        assert!(report.errors.is_empty(), "{report:?}");
    }

    #[test]
    fn remove_dir_all_forced_clears_read_only_trees_and_tolerates_missing_paths() {
        let temp = FakeTemp::new();
        let tree = temp.dir("tree/a/b");
        make_read_only(&tree.join("payload.bin"));
        make_read_only(&tree);
        make_read_only(&temp.0.join("tree").join("a"));
        remove_dir_all_forced(&temp.0.join("tree")).unwrap();
        assert!(!temp.0.join("tree").exists());
        remove_dir_all_forced(&temp.0.join("tree")).unwrap();
    }

    #[test]
    fn live_own_and_unverifiable_owners_are_never_removed() {
        let temp = FakeTemp::new();
        let me = std::process::id();
        let mut kept = Vec::new();
        for pid in [me, ALIVE, UNKNOWN] {
            kept.push(temp.target(pid));
            kept.push(temp.dir(&format!("sace-run-tests-{pid}-0")));
            kept.push(temp.dir(&format!("sace-exportpr-{pid}-0")));
        }
        // Ten days old: age alone never reaps a live or unverifiable owner's dir.
        let now = temp.clock() + HOUR * 240;

        let report = temp.sweep(now, &standard_probe());

        assert!(report.removed.is_empty(), "{report:?}");
        assert_eq!(report.kept, kept.len());
        for dir in &kept {
            assert!(dir.join("payload.bin").is_file(), "{}", dir.display());
        }
    }

    #[test]
    fn own_pid_target_survives_the_real_os_probe() {
        let temp = FakeTemp::new();
        let own = temp.target(std::process::id());
        assert_eq!(probe_pid(std::process::id()), PidLiveness::Alive);

        let report = sweep_stale_scratch(&temp.0, &config(temp.clock() + HOUR * 240));

        assert!(own.join("payload.bin").is_file(), "{report:?}");
        assert!(report.removed.is_empty(), "{report:?}");
    }

    #[test]
    fn dead_owner_scratch_dirs_are_removed_once_older_than_max_age() {
        let temp = FakeTemp::new();
        let scratch = [
            temp.dir(&format!("sace-run-tests-{DEAD}-1")),
            temp.dir(&format!("sace-exportpr-{DEAD}-2")),
            temp.dir(&format!("sace-export-pr-{DEAD}-3")),
        ];
        let created = temp.clock();

        let fresh = temp.sweep(created, &standard_probe());
        assert!(fresh.removed.is_empty(), "fresh dirs are kept: {fresh:?}");
        assert_eq!(fresh.kept, scratch.len());
        assert!(scratch.iter().all(|dir| dir.is_dir()));

        let expired = temp.sweep(created + HOUR + Duration::from_secs(1), &standard_probe());
        assert_eq!(expired.removed.len(), scratch.len(), "{expired:?}");
        assert!(scratch.iter().all(|dir| !dir.exists()));
        assert!(
            expired
                .removed
                .iter()
                .all(|r| r.reason == RemovalReason::DeadOwner && r.bytes == 10)
        );
        assert_eq!(
            expired
                .removed
                .iter()
                .filter(|r| r.kind == ScratchKind::ExportPr)
                .count(),
            2
        );
    }

    #[test]
    fn unrelated_and_malformed_entries_are_never_touched() {
        let temp = FakeTemp::new();
        let mut untouched = Vec::new();
        for rel in [
            "sace-run-tests-stable-slots".to_string(),
            format!("sace-run-tests-{DEAD}"),
            "sace-run-tests-x-1".to_string(),
            format!("sace-exportpr-{DEAD}"),
            format!("sace-syncgit-{DEAD}-0"),
            "unrelated".to_string(),
            format!("{TARGET_ROOT}/0123456789ABCDEF-p{DEAD}"),
            format!("{TARGET_ROOT}/zzzz-p{DEAD}"),
            format!("{TARGET_ROOT}/{HASH}-p{DEAD}x"),
        ] {
            untouched.push(temp.dir(&rel));
        }
        // SACE names that are plain files, not directories.
        let file = temp.0.join(format!("sace-run-tests-{DEAD}-7"));
        fs::write(&file, PAYLOAD).unwrap();
        let target_file = temp
            .0
            .join(TARGET_ROOT)
            .join(format!("{HASH}-p{}", DEAD - 1));
        fs::write(&target_file, PAYLOAD).unwrap();
        #[cfg(unix)]
        let links = {
            let outside = temp.dir("outside");
            let link = temp.0.join(format!("sace-run-tests-{DEAD}-9"));
            std::os::unix::fs::symlink(&outside, &link).unwrap();
            let target_link = temp
                .0
                .join(TARGET_ROOT)
                .join(format!("{HASH}-p{}", DEAD - 2));
            std::os::unix::fs::symlink(&outside, &target_link).unwrap();
            vec![link, target_link]
        };
        let probe = FakeProbe(BTreeMap::from([
            (DEAD, PidLiveness::Dead),
            (DEAD - 1, PidLiveness::Dead),
            (DEAD - 2, PidLiveness::Dead),
        ]));

        let report = temp.sweep(temp.clock() + HOUR * 240, &probe);

        assert!(report.removed.is_empty(), "{report:?}");
        assert!(report.errors.is_empty(), "{report:?}");
        for dir in &untouched {
            assert!(dir.join("payload.bin").is_file(), "{}", dir.display());
        }
        assert!(file.is_file() && target_file.is_file());
        #[cfg(unix)]
        for link in links {
            assert!(
                fs::symlink_metadata(&link)
                    .unwrap()
                    .file_type()
                    .is_symlink()
            );
            assert!(
                link.join("payload.bin").is_file(),
                "the link target is intact"
            );
        }
    }

    #[test]
    fn real_os_probe_reaps_a_target_dir_of_an_exited_child() {
        let exe = std::env::current_exe().unwrap();
        let mut child = sace_host::command(exe)
            .arg("--list")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let pid = child.id();
        child.wait().unwrap();
        assert_eq!(probe_pid(pid), PidLiveness::Dead, "exited child {pid}");

        let temp = FakeTemp::new();
        let dead = temp.target(pid);
        let own = temp.target(std::process::id());

        let report = sweep_stale_scratch(&temp.0, &config(temp.clock()));

        assert!(!dead.exists(), "{report:?}");
        assert!(own.is_dir(), "{report:?}");
    }

    #[test]
    fn cleanup_own_targets_matches_the_exact_pid_only() {
        let temp = FakeTemp::new();
        let one = temp.target(1);
        let twelve = temp.target(12);
        let other_hash = temp.dir(&format!("{TARGET_ROOT}/fedcba9876543210-p1"));
        let scratch = temp.dir("sace-run-tests-1-0");

        let report = cleanup_own_targets(&temp.0, 1);

        assert!(!one.exists() && !other_hash.exists(), "{report:?}");
        assert!(twelve.is_dir(), "-p1 must never match -p12");
        assert!(scratch.is_dir(), "only target dirs are cleaned on exit");
        assert_eq!(report.removed.len(), 2);
        assert!(
            report
                .removed
                .iter()
                .all(|r| r.reason == RemovalReason::OwnerExit)
        );
        assert!(
            cleanup_own_targets(&temp.0.join("missing"), 1)
                .removed
                .is_empty()
        );
    }

    #[test]
    fn an_owner_seen_alive_again_right_before_removal_keeps_its_dir() {
        /// `Dead` on the first probe, `Alive` afterwards: the PID was reused mid-sweep.
        struct ReusedPid(std::cell::Cell<u32>);
        impl PidProbe for ReusedPid {
            fn liveness(&self, _pid: u32) -> PidLiveness {
                let calls = self.0.get();
                self.0.set(calls + 1);
                if calls == 0 {
                    PidLiveness::Dead
                } else {
                    PidLiveness::Alive
                }
            }
        }
        let temp = FakeTemp::new();
        let target = temp.target(DEAD);
        let probe = ReusedPid(std::cell::Cell::new(0));
        let report = sweep_stale_scratch_with(
            &temp.0,
            &config(temp.clock()),
            &probe,
            &AtomicBool::new(false),
        );
        assert!(target.join("payload.bin").is_file(), "{report:?}");
        assert!(report.removed.is_empty() && report.errors.is_empty());
        assert_eq!((report.kept, probe.0.get()), (1, 2));

        let temp = FakeTemp::new();
        let scratch = temp.dir(&format!("sace-run-tests-{DEAD}-1"));
        let probe = ReusedPid(std::cell::Cell::new(0));
        let now = temp.clock() + HOUR * 2;
        let report =
            sweep_stale_scratch_with(&temp.0, &config(now), &probe, &AtomicBool::new(false));
        assert!(scratch.join("payload.bin").is_file(), "{report:?}");
        assert!(report.removed.is_empty());
    }

    #[test]
    fn a_raised_cancel_flag_stops_before_removing_anything() {
        let temp = FakeTemp::new();
        let dead = temp.target(DEAD);
        let report = sweep_stale_scratch_with(
            &temp.0,
            &config(temp.clock()),
            &standard_probe(),
            &AtomicBool::new(true),
        );
        assert!(report.cancelled);
        assert!(dead.is_dir());
    }

    #[test]
    fn size_cap_reports_but_never_evicts_live_targets() {
        let temp = FakeTemp::new();
        let dead = temp.target(DEAD);
        let own = temp.target(std::process::id());
        let alive = temp.target(ALIVE);
        let mut capped = config(temp.clock());
        capped.target_cache_max_bytes = Some(1);

        let report =
            sweep_stale_scratch_with(&temp.0, &capped, &standard_probe(), &AtomicBool::new(false));

        assert!(!dead.exists());
        assert!(own.is_dir() && alive.is_dir(), "{report:?}");
        assert_eq!(report.target_cache_bytes, Some(20));
        assert_eq!(report.warnings.len(), 1, "{report:?}");
        assert_eq!(report.to_json()["removed"][0]["reason"], "dead_owner");
    }
}
