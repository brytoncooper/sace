//! Sandboxed `run_tests`: project a snapshot (an open staged tx, or a committed ref) into an
//! ephemeral scratch workspace and run ONE explicit command in it, with a hard timeout and
//! bounded output.
//!
//! **Sparse overlay materialization** (works on 61k-file / multi-GB monorepos): only the
//! directories that are ancestors of a projected or deleted file, or of any snapshot source file
//! in the same PACKAGE as one (nearest ancestor holding a manifest such as `package.json` or
//! `Cargo.toml`; the whole repo when there is none) (`touched dirs`) are real directories in the
//! scratch workspace. Every other
//! directory of `repo_root` (`node_modules`, `cdk.out`, `.venv`, docs, assets) is ONE symlink.
//! Untouched files in touched dirs are COPIED with `std::fs::copy`, which is a copy-on-write
//! clone where the filesystem supports it (`fclonefileat` on APFS; `copy_file_range`, which
//! reflinks on btrfs / XFS, on Linux) and a plain byte copy elsewhere; module resolvers that
//! follow `realpath` (Node, `tsgo`) therefore never escape into `repo_root`. Only files above
//! [`COPY_MAX_BYTES`] past the per-run [`LARGE_COPY_BUDGET_BYTES`] are still hard-linked
//! (`hardlinked_files`; a symlink across devices). Projected files are written as brand-new files
//! (never through a link); deleted containers' files are simply absent. A small snapshot projects every container (`full` mode, so the
//! workspace always reflects the snapshot even when `repo_root` is stale); above
//! [`FULL_PROJECTION_MAX_CONTAINERS`] containers only the containers that differ from the
//! imported root snapshot, the tx's touched containers and their callers are projected
//! (`delta` mode) from an `O(k)` closure snapshot.
//!
//! Delta mode assumes `repo_root` holds the imported root snapshot (what `--import` read). When
//! `gc_sweep` has reclaimed that snapshot, runs fall back to `full` (with `projection_note`),
//! and tracked source files on disk absent from the snapshot's live `source_paths` are pruned
//! via the active [`LanguageAdapter`].
//!
//! Safety properties:
//! - **No shell**: `command` + `args` are passed straight to `execve` (no interpolation).
//! - **`repo_root` is never written by SACE**: nothing is ever written through a link.
//! - **Write isolation of touched dirs**: every file in a touched directory (the edited files'
//!   siblings, the whole package of an edited file, the repo root) is an independent inode, so a
//!   test command that overwrites, truncates, appends to, renames or deletes it never changes
//!   `repo_root`. The residual write paths are exactly (a) writes INTO a symlinked untouched
//!   directory (the price of an `O(touched dirs)` workspace: dependency trees, docs, other
//!   packages), (b) in-place rewrites of a hard-linked over-budget large file
//!   (`hardlinked_files`, 0 unless touched dirs hold more than [`LARGE_COPY_BUDGET_BYTES`] of
//!   files above [`COPY_MAX_BYTES`]) and (c) writes through a symlink that `repo_root` itself
//!   keeps in a touched dir: it is recreated verbatim, so a relative target resolves inside the
//!   sandbox but an absolute one (or one climbing out via `..`) still names the real file.
//!   `.git` / caches are skipped, untouched build-output and
//!   tool-cache dirs ([`BUILD_OUTPUT_DIRS`]) are recreated in the sandbox, and
//!   `PYTHONDONTWRITEBYTECODE=1` is set to keep common tools from writing through (a).
//! - **Build outputs stay in the sandbox**: in every touched directory (the repo root and each
//!   package holding a projected / deleted file) untouched [`BUILD_OUTPUT_DIRS`] (`target`,
//!   `dist`, `build`, `.next`, `coverage`, ...) are omitted instead of symlinked, so `tsc` /
//!   `cargo` / bundlers create fresh ones inside the workspace; and EVERY command (also
//!   `sh -c "cargo test"`) gets `CARGO_TARGET_DIR` = [`isolated_cargo_target_dir`], outside
//!   `repo_root`.
//! - **Zero leaked temp dirs**: the scratch dir is removed by a RAII guard on every exit path
//!   (success, error, timeout, panic unwind); removal never follows links.
//! - **GC pin safety**: a committed-ref run pins its snapshot (`test:<pid>:<seq>`) before reading
//!   it and unpins in a RAII guard. A staged-tx run reads only the tx's own pinned base.
//! - **Bounded resources**: the child runs in its own process group and the whole group is
//!   killed on timeout; stdout / stderr are drained on bounded reader threads that are never
//!   joined unboundedly.

#[cfg(test)]
use crate::runner_port::quint_test_call;
pub use crate::runner_port::{
    apply_impact_plan, apply_impact_plan_in, apply_in_suite, cargo_package_of, scope_to_packages,
    test_runner_kind,
};
use crate::runner_port::{full_run, with_local_runner};
use crate::{McpServer, ToolResponse, str_param, string_list, to_json};
pub(crate) use exec::committed_reference_paths;
use sace_engine::slice::text_changed_containers;
use sace_engine::{LanguageAdapter, ObjectStore, WarningDelivery};
use sace_model::{Commit, ContainerId, Snapshot};
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

mod exec;
mod overlay;

#[cfg(test)]
mod tests;

mod warm_slot;

#[cfg(all(test, unix))]
use exec::kill_group_args;
#[cfg(all(test, windows))]
use exec::pathext_program;
#[cfg(test)]
use exec::{
    NICE_BIN, Outcome, WrapperAction, build_niceness, cargo_build_jobs,
    cargo_profile_debug_defaults, child_args, child_command, elapsed_ms, go_env_overrides,
    is_secret_env_key, rustc_wrapper_action, secret_env_to_scrub, spawn_and_wait,
};
use exec::{execute, package_root, write_new_file};
#[cfg(all(test, windows))]
use overlay::strip_verbatim_drive;
use overlay::{Overlay, is_store_file};
#[cfg(all(test, windows))]
use sace_host::{junction, link_any, plain_path};
use warm_slot::{SlotRecorder, SlotWant, materialize_slot, place_fresh, same_file_bytes};
#[cfg(test)]
use warm_slot::{SlotWorkspace, materialize, slot_target_base_for};

pub const DEFAULT_TIMEOUT_MS: u64 = 60_000;
pub const MIN_TIMEOUT_MS: u64 = 1_000;
pub const MAX_TIMEOUT_MS: u64 = 300_000;
pub const DEFAULT_MAX_OUTPUT_BYTES: usize = 65_536;
pub const MIN_MAX_OUTPUT_BYTES: usize = 1_024;
pub const MAX_MAX_OUTPUT_BYTES: usize = 262_144;

/// `auto` projection mode projects every container up to this many, else only the delta.
pub const FULL_PROJECTION_MAX_CONTAINERS: usize = 2_048;

/// Untouched files of touched dirs up to this size are always copied (a copy-on-write clone
/// where the filesystem supports it); larger ones draw on [`LARGE_COPY_BUDGET_BYTES`].
pub const COPY_MAX_BYTES: u64 = 8 * 1024 * 1024;

/// Per-run byte budget for copying untouched files above [`COPY_MAX_BYTES`] into touched dirs
/// (free on APFS / reflink filesystems, a real copy on ext4): past it a large file is hard-linked
/// (`hardlinked_files`), the only file-level write path back into `repo_root`.
pub const LARGE_COPY_BUDGET_BYTES: u64 = 64 * 1024 * 1024;

/// Directories never linked or copied into the scratch workspace (VCS metadata, lint caches).
/// Build-output directories are handled separately by [`BUILD_OUTPUT_DIRS`].
const SKIP_DIRS: &[&str] = &[".git", ".hg", ".svn", ".mypy_cache", ".ruff_cache"];

/// Files marking a package / project root: source dirs of a package holding a projected file
/// are mirrored, other packages are symlinked whole.
const PACKAGE_MANIFESTS: &[&str] = &[
    "Package.swift",
    "lakefile.lean",
    "lakefile.toml",
    "package.json",
    "deno.json",
    "Cargo.toml",
    "pyproject.toml",
    "setup.py",
    "setup.cfg",
    "go.mod",
    "pom.xml",
    "build.gradle",
    "build.gradle.kts",
    "Gemfile",
    "composer.json",
];

/// How long reader threads may take to hit EOF after the child (group) is gone.
const READER_GRACE: Duration = Duration::from_secs(2);

static NEXT_RUN: AtomicU64 = AtomicU64::new(0);

/// How much of the snapshot to project (`run_tests` `projection` parameter).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProjectionMode {
    /// `full` up to [`FULL_PROJECTION_MAX_CONTAINERS`] containers, else `delta`.
    Auto,
    /// Project every container of the snapshot.
    Full,
    /// Project only containers that differ from the imported root snapshot (plus a staged tx's
    /// touched containers and their callers); everything else comes from `repo_root`.
    Delta,
}

impl ProjectionMode {
    pub fn parse(raw: Option<&str>) -> Result<Self, String> {
        match raw {
            None | Some("auto") => Ok(Self::Auto),
            Some("full") => Ok(Self::Full),
            Some("delta") => Ok(Self::Delta),
            Some(other) => Err(format!(
                "unknown projection `{other}` (expected auto | full | delta)"
            )),
        }
    }
}

/// What to project into the workspace.
#[derive(Debug, Clone)]
pub struct Materialization {
    /// Snapshot (full, or an `O(k)` closure) holding every container to project.
    pub snapshot: Snapshot,
    /// Containers to project (`None`: every container of `snapshot`).
    pub project: Option<BTreeSet<ContainerId>>,
    /// Relative files of `repo_root` the snapshot deleted (left out of the overlay).
    pub deleted_paths: BTreeSet<String>,
    /// Every source file path of the snapshot: their directories are mirrored (never symlinked)
    /// and their untouched files hard-linked.
    pub source_paths: BTreeSet<String>,
    pub delta: bool,
    /// Why the planner picked this mode when it differs from the request (e.g. `delta`
    /// requested but the imported root snapshot was garbage-collected).
    pub note: Option<String>,
}

impl Materialization {
    /// Every container of `snapshot` (`full` mode); `reference_paths` absent from it were deleted.
    pub fn full(snapshot: Snapshot, reference_paths: &BTreeSet<String>) -> Self {
        let live: BTreeSet<String> = snapshot
            .containers
            .values()
            .map(|c| c.path_meta.clone())
            .collect();
        Self {
            deleted_paths: reference_paths.difference(&live).cloned().collect(),
            source_paths: live,
            snapshot,
            project: None,
            delta: false,
            note: None,
        }
    }
}

/// Whether a run over `snapshot_id` uses delta projection.
pub fn use_delta(
    store: &dyn ObjectStore,
    snapshot_id: &str,
    mode: ProjectionMode,
    has_repo_root: bool,
) -> Result<bool, String> {
    Ok(match mode {
        _ if !has_repo_root => false,
        ProjectionMode::Full => false,
        ProjectionMode::Delta => true,
        ProjectionMode::Auto => {
            store
                .container_count_in_snapshot(snapshot_id)
                .map_err(|e| e.to_string())?
                > FULL_PROJECTION_MAX_CONTAINERS
        }
    })
}

/// Snapshot of the root (imported) ancestor of `commit_id`: what `repo_root` holds on disk.
pub fn root_snapshot_of(store: &dyn ObjectStore, commit_id: &str) -> Option<String> {
    let ancestors = store.ancestors(commit_id).ok()?;
    ancestors.iter().find_map(|a| {
        store
            .get_commit(a)
            .ok()
            .filter(|c| c.parents.is_empty())
            .map(|c| c.snapshot_id)
    })
}

/// Delta plan: containers differing between `disk_snapshot` (what `repo_root` holds) and
/// `snapshot_id` (O(k) via `ObjectStore::changed_containers_between`, else a full-snapshot diff),
/// plus `extra`; `load` materializes the projected snapshot for that seed set. `Ok(None)` when
/// the disk reference snapshot no longer exists (e.g. reclaimed by `gc_sweep`): callers then
/// fall back to a full projection.
pub fn plan_delta(
    store: &dyn ObjectStore,
    disk_snapshot: &str,
    snapshot_id: &str,
    extra: BTreeSet<ContainerId>,
    load: &dyn Fn(&BTreeSet<ContainerId>) -> Result<Snapshot, String>,
) -> Result<Option<Materialization>, String> {
    if !store.has_snapshot(disk_snapshot) {
        return Ok(None);
    }
    let changed = store
        .changed_containers_between(disk_snapshot, snapshot_id)
        .map_err(|e| e.to_string())?;
    let mut seeds = if let Some(changed) = changed {
        changed
    } else {
        let disk = store
            .get_snapshot(disk_snapshot)
            .map_err(|e| e.to_string())?;
        let now = store.get_snapshot(snapshot_id).map_err(|e| e.to_string())?;
        text_changed_containers(&disk, &now)
    };
    seeds.extend(extra);
    let snapshot = load(&seeds)?;
    let project: BTreeSet<ContainerId> = seeds
        .iter()
        .filter(|c| snapshot.containers.contains_key(*c))
        .cloned()
        .collect();
    let projected_paths: BTreeSet<&str> = project
        .iter()
        .filter_map(|c| snapshot.containers.get(c))
        .map(|c| c.path_meta.as_str())
        .collect();
    let mut deleted_paths = BTreeSet::new();
    for (cid, disk_ctr) in store
        .get_containers_in_snapshot(disk_snapshot, &seeds)
        .map_err(|e| e.to_string())?
    {
        let moved_or_gone = snapshot
            .containers
            .get(&cid)
            .is_none_or(|now| now.path_meta != disk_ctr.path_meta);
        if moved_or_gone && !projected_paths.contains(disk_ctr.path_meta.as_str()) {
            deleted_paths.insert(disk_ctr.path_meta);
        }
    }
    let mut source_paths = store
        .container_paths_in_snapshot(snapshot_id)
        .map_err(|e| e.to_string())?;
    source_paths.extend(projected_paths.iter().map(|p| (*p).to_string()));
    Ok(Some(Materialization {
        snapshot,
        project: Some(project),
        deleted_paths,
        source_paths,
        delta: true,
        note: None,
    }))
}

/// Note attached to a full-projection fallback of a requested / automatic delta run.
pub const DELTA_FALLBACK_NOTE: &str = "delta projection unavailable: the imported root snapshot (what repo_root holds) was garbage-collected; projected every container instead";

/// What to run and how long / how much output to allow (all bounds clamped).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TestRunSpec {
    pub command: String,
    pub args: Vec<String>,
    pub timeout_ms: u64,
    pub max_output_bytes: usize,
    /// Extra environment for the command (e.g. the `record_runtime_edges` tracer hook).
    pub env: Vec<(String, String)>,
    /// Working directory relative to the workspace root (`sace.toml` `[tests.<name>].cwd`,
    /// #142); `None` runs at the workspace root.
    pub cwd: Option<String>,
    /// Operator knobs (scaffold caps, timeout ceiling, `RUSTC_WRAPPER`) this run honours.
    pub config: TestRunConfig,
    /// `[sandbox]` reuse / isolate overrides from `sace.toml` (#222 M5/M7).
    pub sandbox: crate::repo_config::SandboxSection,
    /// Per-branch `install_packages` dependency workspace (`deps-workspace/<branch>`, #222 H2).
    pub deps_workspace: Option<PathBuf>,
}

impl TestRunSpec {
    /// Build a spec under the environment's [`TestRunConfig::from_env`]: `timeout_ms` is
    /// clamped to `1_000..=300_000` (default `60_000`, or `SACE_RUN_TESTS_DEFAULT_TIMEOUT_MS`)
    /// unless `SACE_RUN_TESTS_MAX_TIMEOUT_MS` raises the ceiling, and `max_output_bytes` to `1_024..=262_144` (default `65_536`).
    pub fn new(
        command: impl Into<String>,
        args: Vec<String>,
        timeout_ms: Option<u64>,
        max_output_bytes: Option<u64>,
    ) -> Self {
        Self::configured(
            TestRunConfig::from_env(),
            command,
            args,
            timeout_ms,
            max_output_bytes,
        )
    }

    /// Build a spec under an explicit `config`: `timeout_ms` is clamped to
    /// `1_000..=config.max_timeout_ms` (itself bounded by [`HARD_MAX_TIMEOUT_MS`]; default
    /// `60_000`, never above the ceiling) and `max_output_bytes` to `1_024..=262_144`.
    #[must_use]
    pub fn configured(
        config: TestRunConfig,
        command: impl Into<String>,
        args: Vec<String>,
        timeout_ms: Option<u64>,
        max_output_bytes: Option<u64>,
    ) -> Self {
        let max_out = max_output_bytes
            .map_or(DEFAULT_MAX_OUTPUT_BYTES, |n| {
                usize::try_from(n).unwrap_or(usize::MAX)
            })
            .clamp(MIN_MAX_OUTPUT_BYTES, MAX_MAX_OUTPUT_BYTES);
        let ceiling = config
            .max_timeout_ms
            .clamp(MIN_TIMEOUT_MS, HARD_MAX_TIMEOUT_MS);
        Self {
            command: command.into(),
            args,
            timeout_ms: timeout_ms
                .unwrap_or(config.default_timeout_ms)
                .clamp(MIN_TIMEOUT_MS, ceiling),
            max_output_bytes: max_out,
            env: Vec::new(),
            cwd: None,
            config,
            sandbox: crate::repo_config::SandboxSection::default(),
            deps_workspace: None,
        }
    }

    /// Build into `dir` (`CARGO_TARGET_DIR`, e.g. a `sace-server` test slot's private target
    /// dir) unless `env` already names a `CARGO_TARGET_DIR` of the caller's own.
    #[must_use]
    pub fn with_default_cargo_target_dir(mut self, dir: &Path) -> Self {
        if !self.env.iter().any(|(key, _)| {
            key == "CARGO_TARGET_DIR"
                || (cfg!(windows) && key.eq_ignore_ascii_case("CARGO_TARGET_DIR"))
        }) {
            self.env.push((
                "CARGO_TARGET_DIR".to_string(),
                dir.to_string_lossy().into_owned(),
            ));
        }
        self
    }
}

/// Which snapshot to test.
#[derive(Debug, Clone)]
pub enum RunTarget {
    /// An open transaction's overlay, already planned by the caller (it owns the tx).
    Staged { tx_id: u64, plan: Materialization },
    /// A committed snapshot (resolved from a ref or commit id); pinned for the whole run.
    Committed {
        commit: Commit,
        mode: ProjectionMode,
    },
}

/// `run_tests` result (serialized verbatim as the MCP tool result).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TestRunReport {
    /// Ordered results for the commands that ran in a compound request.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub commands: Option<Vec<CommandRunReport>>,
    pub passed: bool,
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub duration_ms: u64,
    pub snapshot_id: String,
    pub tx_id: Option<u64>,
    pub stdout: String,
    pub stderr: String,
    pub truncated: bool,
    /// The workspace the command ran in: an ephemeral scratch dir (already removed), or a Cargo
    /// test slot's stable workspace (kept, and delta-synced again by the slot's next run).
    pub workspace: String,
    /// Stable-workspace runs only ([`PreparedTestRun::with_workspace_slot`]): what syncing the
    /// staged run into the slot's workspace kept, rewrote and removed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace_sync: Option<SlotSync>,
    /// `full` (every container projected) or `delta` (only changed containers).
    pub projection_mode: String,
    pub files_projected: usize,
    /// Untouched `repo_root` files placed in touched dirs (copied + cloned + hard-linked).
    pub scaffold_files: usize,
    /// Small (<= [`COPY_MAX_BYTES`]) untouched non-source files copied into touched dirs.
    pub copied_files: usize,
    pub copied_bytes: u64,
    /// Untouched SOURCE files and budgeted large files of touched dirs copied as independent
    /// inodes (a copy-on-write clone where the filesystem supports it), never linked.
    pub cloned_files: usize,
    pub cloned_bytes: u64,
    /// Over-budget large files hard-linked to `repo_root` (writes to them are NOT isolated).
    pub hardlinked_files: usize,
    /// Untouched directories materialized as ONE symlink each.
    pub linked_dirs: usize,
    /// Untouched build-output dirs ([`BUILD_OUTPUT_DIRS`]) of touched dirs left out of the
    /// workspace (never linked to `repo_root`) so builds write only inside the sandbox.
    pub isolated_build_dirs: usize,
    /// Files of deleted containers left out of the workspace.
    pub deleted_files: usize,
    /// Time spent materializing the workspace (projection + overlay), excluding the command.
    pub materialize_ms: u64,
    /// Why the projection mode differs from the requested one, if it does.
    pub projection_note: Option<String>,
    /// `impacted_only`: the impacted test names the appended filters selected (absent: the
    /// full command ran).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub impacted_tests: Option<Vec<String>>,
    /// `impacted_only`: how the run was narrowed, or why it ran in full.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub impact_note: Option<String>,
    /// Selection outcome when impact filtering was requested.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub impact_selection: Option<&'static str>,
}

/// Result of a single command in a compound test run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CommandRunReport {
    pub command: String,
    pub args: Vec<String>,
    pub passed: bool,
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub duration_ms: u64,
    pub stdout: String,
    pub stderr: String,
    pub truncated: bool,
}

/// RAII scratch directory: thin wrapper over [`sace_host::ScratchDir`] honoring
/// [`scratch_base_dir`] and formatting errors with [`path_error`].
#[derive(Debug)]
pub(crate) struct ScratchDir(sace_host::ScratchDir);

impl ScratchDir {
    pub(crate) fn path(&self) -> &Path {
        self.0.path()
    }

    pub(crate) fn create() -> Result<Self, String> {
        Self::create_in(&scratch_base_dir(), "sace-run-tests")
    }

    /// A fresh, uniquely named directory `<base>/<prefix>-<pid>-<seq>` (canonicalized), removed
    /// with everything in it (never following links) when the guard drops.
    pub(crate) fn create_in(base: &Path, prefix: &str) -> Result<Self, String> {
        sace_host::ScratchDir::create_in(base, prefix)
            .map(Self)
            .map_err(|e| path_error("create scratch dir", base, &e))
    }
}

/// Environment variables naming the scratch root every `run_tests` projection, per-process
/// Cargo target dir and test-slot workspace lives under (issue #282), in priority order: the
/// first non-empty ABSOLUTE value wins. Point it at a short path (e.g. `C:\.sace\t`) on Windows
/// so deep repository paths stay under the 260-char `MAX_PATH`.
pub const SCRATCH_ROOT_ENV_VARS: [&str; 2] = ["SACE_SCRATCH_ROOT", "SACE_SCRATCH_DIR"];

/// The scratch root pinned for this process by `sace-server serve --scratch-root`.
static SCRATCH_ROOT_OVERRIDE: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

/// Pin this process's scratch root (`sace-server serve --scratch-root <dir>`): `root` must be
/// absolute and is created if missing. It wins over [`SCRATCH_ROOT_ENV_VARS`]. Pinning the same
/// root twice is a no-op; pinning a different one once a root is pinned is an error.
pub fn set_scratch_root(root: PathBuf) -> Result<(), String> {
    if !root.is_absolute() {
        return Err(format!(
            "--scratch-root {} must be an absolute path",
            root.display()
        ));
    }
    fs::create_dir_all(&root).map_err(|e| path_error("create scratch root", &root, &e))?;
    match SCRATCH_ROOT_OVERRIDE.set(root) {
        Ok(()) => Ok(()),
        Err(root) if SCRATCH_ROOT_OVERRIDE.get() == Some(&root) => Ok(()),
        Err(root) => Err(format!(
            "scratch root already pinned; cannot repin it to {}",
            root.display()
        )),
    }
}

/// The directory `run_tests` stages its scratch projections (`sace-run-tests-<pid>-<seq>`) and
/// per-process Cargo target dirs (`sace-t/<hash>-p<pid>`, test-slot workspaces inside) under:
/// - the `--scratch-root` pinned by [`set_scratch_root`], else
/// - the first absolute [`SCRATCH_ROOT_ENV_VARS`] value (created if missing), else
/// - on Windows, the short per-user `<drive>:\.sace\<user>\t` (#296) when it can be created
///   and written (issue #282:
///   `C:\Users\<user>\AppData\Local\Temp\...` alone eats ~40 of the 260 `MAX_PATH` chars), else
/// - [`std::env::temp_dir`].
#[must_use]
pub fn scratch_base_dir() -> PathBuf {
    if let Some(root) = SCRATCH_ROOT_OVERRIDE.get() {
        return root.clone();
    }
    if let Some(root) = configured_scratch_root(|key| std::env::var_os(key))
        && fs::create_dir_all(&root).is_ok()
    {
        return root;
    }
    default_scratch_base_dir()
}

/// [`scratch_base_dir`] as this process would resolve it, WITHOUT creating or probing anything
/// (for reports such as `sace-server doctor`): the pinned root, else the first absolute
/// [`SCRATCH_ROOT_ENV_VARS`] value, else (on Windows) the short per-user
/// `<drive>:\.sace\<user>\t` when it already exists, else [`std::env::temp_dir`].
#[must_use]
pub fn scratch_base_dir_for_report() -> PathBuf {
    if let Some(root) = SCRATCH_ROOT_OVERRIDE.get() {
        return root.clone();
    }
    if let Some(root) = configured_scratch_root(|key| std::env::var_os(key)) {
        return root;
    }
    #[cfg(windows)]
    {
        let system_drive = std::env::var_os("SystemDrive");
        let temp_dir = std::env::temp_dir().to_string_lossy().into_owned();
        if let Some(root) = short_scratch_root_candidate(
            &temp_dir,
            system_drive
                .as_deref()
                .map(|d| d.to_string_lossy())
                .as_deref(),
            &scratch_user_identity(|key| std::env::var_os(key), &temp_dir),
        )
        .filter(|root| root.is_dir())
        {
            return root;
        }
    }
    std::env::temp_dir()
}

/// The first non-empty absolute [`SCRATCH_ROOT_ENV_VARS`] value `get` returns.
#[must_use]
pub fn configured_scratch_root(
    get: impl Fn(&str) -> Option<std::ffi::OsString>,
) -> Option<PathBuf> {
    SCRATCH_ROOT_ENV_VARS
        .iter()
        .filter_map(|key| get(key))
        .filter(|raw| !raw.is_empty())
        .map(PathBuf::from)
        .find(|root| root.is_absolute())
}

/// [`scratch_base_dir`] without an explicit root: the probed Windows short root, else the temp
/// dir.
fn default_scratch_base_dir() -> PathBuf {
    #[cfg(windows)]
    {
        static SHORT_ROOT: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();
        let short = SHORT_ROOT.get_or_init(|| {
            let system_drive = std::env::var_os("SystemDrive");
            let temp_dir = std::env::temp_dir().to_string_lossy().into_owned();
            short_scratch_root_candidate(
                &temp_dir,
                system_drive
                    .as_deref()
                    .map(|d| d.to_string_lossy())
                    .as_deref(),
                &scratch_user_identity(|key| std::env::var_os(key), &temp_dir),
            )
            .filter(|root| is_writable_dir(root))
        });
        if let Some(root) = short {
            return root.clone();
        }
    }
    std::env::temp_dir()
}

/// The short, per-user Windows scratch root `<drive>:\.sace\<user>\t` on the drive of
/// `temp_dir` (a `C:\...` or `\\?\C:\...` path), else of `system_drive` (`%SystemDrive%`, e.g.
/// `C:`); `None` when neither names a drive letter (e.g. a UNC temp dir). `<user>` is the first
/// 8 hex digits of the SHA-256 of the lowercased `user` identity ([`scratch_user_identity`]), so
/// two accounts on one machine never share, or pre-create for each other, one drive-root
/// scratch tree (#296; the old shared `<drive>:\.sace\t` was).
#[cfg(any(windows, test))]
fn short_scratch_root_candidate(
    temp_dir: &str,
    system_drive: Option<&str>,
    user: &str,
) -> Option<PathBuf> {
    let drive_of = |raw: &str| {
        let raw = raw.strip_prefix(r"\\?\").unwrap_or(raw);
        let mut chars = raw.chars();
        match (chars.next(), chars.next()) {
            (Some(letter), Some(':')) if letter.is_ascii_alphabetic() => {
                Some(letter.to_ascii_uppercase())
            }
            _ => None,
        }
    };
    let drive = drive_of(temp_dir).or_else(|| system_drive.and_then(drive_of))?;
    let user = sace_model::sha256_hex(user.to_lowercase().as_bytes());
    let user = user.get(..8).unwrap_or(user.as_str());
    Some(PathBuf::from(format!(r"{drive}:\.sace\{user}\t")))
}

/// Who this process runs as, for the per-user [`short_scratch_root_candidate`] (#296): the
/// account's profile dir (`%USERPROFILE%`), else `%USERDOMAIN%\%USERNAME%`, else the per-user
/// `temp_dir`.
#[cfg(any(windows, test))]
fn scratch_user_identity(
    get: impl Fn(&str) -> Option<std::ffi::OsString>,
    temp_dir: &str,
) -> String {
    let var = |key: &str| {
        get(key)
            .map(|value| value.to_string_lossy().into_owned())
            .filter(|value| !value.is_empty())
    };
    var("USERPROFILE")
        .or_else(|| {
            var("USERNAME").map(|name| match var("USERDOMAIN") {
                Some(domain) => format!(r"{domain}\{name}"),
                None => name,
            })
        })
        .unwrap_or_else(|| temp_dir.to_owned())
}

/// Whether `root` exists (created if missing) and a file can be created in it.
#[cfg(windows)]
fn is_writable_dir(root: &Path) -> bool {
    if fs::create_dir_all(root).is_err() {
        return false;
    }
    let probe = root.join(format!(".probe-{}", std::process::id()));
    let created = fs::File::create(&probe).is_ok();
    let _ = fs::remove_file(&probe);
    created
}

/// Windows' classic `MAX_PATH` (260 UTF-16 units including the terminating NUL).
pub const WINDOWS_MAX_PATH: usize = 260;

/// A Windows path this long (or longer) is within reach of `MAX_PATH`: `CreateDirectory` refuses
/// anything over 248 chars even before the file name is appended.
pub const WINDOWS_MAX_PATH_HINT_LEN: usize = 248;

/// The actionable hint for a filesystem failure on a `path_len`-char path with OS error code
/// `raw_os_error`, when it looks like Windows' `MAX_PATH` limit (issue #282): a path of at least
/// [`WINDOWS_MAX_PATH_HINT_LEN`] chars, or `ERROR_FILENAME_EXCED_RANGE` (206). `None` elsewhere
/// (and never off Windows, where `PATH_MAX` is far larger).
#[must_use]
pub fn max_path_hint(
    path_len: usize,
    raw_os_error: Option<i32>,
    is_windows: bool,
) -> Option<String> {
    const ERROR_FILENAME_EXCED_RANGE: i32 = 206;
    let suspicious =
        path_len >= WINDOWS_MAX_PATH_HINT_LEN || raw_os_error == Some(ERROR_FILENAME_EXCED_RANGE);
    (is_windows && suspicious).then(|| {
        format!(
            "the path is {path_len} chars, near or over Windows' {WINDOWS_MAX_PATH}-char \
             MAX_PATH: set SACE_SCRATCH_ROOT (or `sace-server serve --scratch-root`) to a short \
             directory such as C:\\.sace\\t, or enable long paths (registry \
             HKLM\\SYSTEM\\CurrentControlSet\\Control\\FileSystem LongPathsEnabled=1); \
             `sace-server doctor --runtime` reports the headroom (path_headroom)"
        )
    })
}

/// `"<action> <path>: <error>"`, plus the [`max_path_hint`] when the failure looks like Windows'
/// `MAX_PATH`.
pub(crate) fn path_error(action: &str, path: &Path, error: &std::io::Error) -> String {
    let message = format!("{action} {}: {error}", path.display());
    match max_path_hint(path.as_os_str().len(), error.raw_os_error(), cfg!(windows)) {
        Some(hint) => format!("{message} (hint: {hint})"),
        None => message,
    }
}

/// RAII GC pin on a committed snapshot for the duration of a run.
struct PinGuard<'a> {
    store: &'a mut dyn ObjectStore,
    pin_id: String,
}

impl Drop for PinGuard<'_> {
    fn drop(&mut self) {
        self.store.unpin(&self.pin_id);
    }
}

impl<'a> PinGuard<'a> {
    fn acquire(store: &'a mut dyn ObjectStore, snapshot_id: &str) -> Result<Self, String> {
        let pin_id = format!(
            "test:{}:{}",
            std::process::id(),
            NEXT_RUN.fetch_add(1, Ordering::Relaxed)
        );
        store
            .pin_snapshot(&pin_id, snapshot_id.to_string())
            .map_err(|e| format!("failed to pin snapshot {snapshot_id}: {e}"))?;
        Ok(Self { store, pin_id })
    }

    fn store(&self) -> &dyn ObjectStore {
        &*self.store
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "wall-clock read used ONLY for the run_tests timeout and duration telemetry; never \
              feeds engine state, hashes or snapshot ids"
)]
fn wall_clock_now() -> Instant {
    Instant::now()
}

/// A `run_tests` call planned by [`prepare_tests`] (Phase A, under the caller's store / server
/// locks). It owns everything the command needs (the planned snapshot is already read, and a
/// committed snapshot already unpinned), so [`PreparedTestRun::run`] projects, materializes and
/// runs it with NO `ObjectStore` and no lock: `sace-server` drops both repo mutexes in between.
#[derive(Debug, Clone)]
pub struct PreparedTestRun {
    plan: Materialization,
    spec: TestRunSpec,
    batch: Option<CommandBatch>,
    tx_id: Option<u64>,
    repo_root: Option<PathBuf>,
    impact: ImpactRun,
    /// Stable workspace to delta-sync into instead of a fresh ephemeral scratch dir
    /// ([`PreparedTestRun::with_workspace_slot`]).
    workspace_slot: Option<PathBuf>,
    /// `workspace_slot`'s warm state ([`PreparedTestRun::with_warm_workspace_slot`]).
    warm_slot: Option<WarmSlot>,
}

#[derive(Debug, Clone)]
struct CommandBatch {
    commands: Vec<(String, Vec<String>)>,
    fail_fast: bool,
}

impl PreparedTestRun {
    /// Record an `impacted_only` plan's outcome ([`apply_impact_plan`]) on the final report.
    #[must_use]
    pub fn with_impact(mut self, impact: ImpactRun) -> Self {
        self.impact = impact;
        self
    }

    /// Build into `dir` unless the spec names its own `CARGO_TARGET_DIR`
    /// ([`TestRunSpec::with_default_cargo_target_dir`]).
    #[must_use]
    pub fn with_cargo_target_dir(mut self, dir: &Path) -> Self {
        self.spec = self.spec.with_default_cargo_target_dir(dir);
        self
    }

    /// Run in the STABLE workspace `dir` (created if missing) instead of a fresh ephemeral
    /// scratch dir: the run is staged as usual, then delta-synced into `dir`
    /// ([`materialize_slot`]), so absolute paths and unchanged files' mtimes survive across runs
    /// and Cargo's incremental fingerprints stay valid. `dir` must be held exclusively by this
    /// run (`sace-server` keys it by its Cargo test slot) and lie outside `repo_root`.
    #[must_use]
    pub fn with_workspace_slot(mut self, dir: &Path) -> Self {
        self.workspace_slot = Some(dir.to_path_buf());
        self
    }

    /// Phase B: project the plan through `adapter`, materialize the workspace, run the command
    /// (hard timeout, process-group kill) and remove an ephemeral workspace on every exit path.
    pub fn run(self, adapter: &dyn LanguageAdapter) -> Result<TestRunReport, String> {
        let report = execute(
            adapter,
            self.repo_root.as_deref(),
            &self.plan,
            &self.spec,
            self.tx_id,
            self.workspace_slot
                .as_deref()
                .map(|dir| (dir, self.warm_slot.as_ref())),
            self.batch.as_ref(),
        )?;
        Ok(self.impact.finish(report))
    }
}

/// Phase A of `run_tests`: validate `spec` and plan `target` against `store`. A committed
/// snapshot is pinned only while it is read here; the result borrows nothing, so the caller can
/// release every repo lock before [`PreparedTestRun::run`].
pub fn prepare_tests(
    store: &mut dyn ObjectStore,
    repo_root: Option<&Path>,
    target: RunTarget,
    spec: TestRunSpec,
) -> Result<PreparedTestRun, String> {
    let spec = with_local_runner(spec, repo_root);
    if spec.command.trim().is_empty() {
        return Err("run_tests requires a non-empty `command`".into());
    }
    let (plan, tx_id) = match target {
        RunTarget::Staged { tx_id, plan } => (plan, Some(tx_id)),
        RunTarget::Committed { commit, mode } => {
            let pin = PinGuard::acquire(store, &commit.snapshot_id)?;
            let st = pin.store();
            let wants_delta = use_delta(st, &commit.snapshot_id, mode, repo_root.is_some())?;
            let delta = match root_snapshot_of(st, &commit.commit_id) {
                Some(disk) if wants_delta => {
                    plan_delta(st, &disk, &commit.snapshot_id, BTreeSet::new(), &|seeds| {
                        st.get_closure_snapshot(&commit.snapshot_id, seeds)
                            .map_err(|e| e.to_string())
                    })?
                }
                _ => None,
            };
            let plan = if let Some(plan) = delta {
                plan
            } else {
                let snapshot = st
                    .get_snapshot(&commit.snapshot_id)
                    .map_err(|e| e.to_string())?;
                let mut plan =
                    Materialization::full(snapshot, &committed_reference_paths(st, &commit));
                if wants_delta {
                    plan.note = Some(DELTA_FALLBACK_NOTE.to_string());
                }
                plan
            };
            // Every byte the run needs is now owned by `plan`: unpin before the command runs.
            drop(pin);
            (plan, None)
        }
    };
    Ok(PreparedTestRun {
        plan,
        spec,
        batch: None,
        tx_id,
        repo_root: repo_root.map(Path::to_path_buf),
        impact: ImpactRun::default(),
        workspace_slot: None,
        warm_slot: None,
    })
}

/// Run `spec` against `target`, projecting through `adapter` and overlaying the rest of
/// `repo_root` (if any): [`prepare_tests`] then [`PreparedTestRun::run`] in one call.
pub fn run_tests(
    store: &mut dyn ObjectStore,
    adapter: &dyn LanguageAdapter,
    repo_root: Option<&Path>,
    target: RunTarget,
    spec: &TestRunSpec,
) -> Result<TestRunReport, String> {
    prepare_tests(store, repo_root, target, spec.clone())?.run(adapter)
}

/// `run_tests` without `command`, `commands` or `suite` (#298): the `sace.toml` `[tests.*]` suites
/// the run targets (the open tx's view, else `ref_name`'s head, with `local.toml`), else the
/// suites discovered in the server's checkout ([`crate::runner_port::discover_test_suites`]).
/// One suite runs as `run_tests(suite:)` would (narrowable); several root-level suites run as
/// one `commands` batch.
fn default_test_run(
    server: &McpServer,
    store: &dyn ObjectStore,
    tx_id: Option<u64>,
    ref_name: &str,
) -> Result<
    (
        Option<crate::repo_config::ResolvedSuite>,
        Option<CommandBatch>,
    ),
    String,
> {
    use crate::repo_config::snapshot;
    let config = match tx_id {
        Some(tx_id) => {
            let tx = server
                .commit_engine()
                .active_tx(tx_id)
                .ok_or_else(|| format!("tx not found: {tx_id}"))?;
            snapshot::load_in_tx(store, tx)
        }
        None => snapshot::load(
            store,
            &McpServer::resolve_commit(store, ref_name)?.snapshot_id,
        ),
    }
    .map_err(|e| format!("`run_tests`: {e}"))?
    .unwrap_or_default();
    let suites = if config.tests.is_empty() {
        let root = server.repo_root().ok_or(
            "`run_tests`: pass `command`, `commands` or `suite` (no checkout to discover test \
             suites in)",
        )?;
        crate::runner_port::discover_test_suites(root, None)
    } else {
        let local = server.local_config()?;
        config
            .tests
            .keys()
            .map(|name| config.resolve_suite(name, local.as_ref()))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())?
    };
    let names = || {
        suites
            .iter()
            .map(|s| s.name.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    };
    match suites.as_slice() {
        [] => Err(
            "`run_tests`: no `command`, `commands` or `suite`, and no test suite was found \
             (declare `[tests.<name>]` in sace.toml)"
                .into(),
        ),
        [one] => Ok((Some(one.clone()), None)),
        many if many.len() > 16 || many.iter().any(|s| s.cwd.is_some() || !s.env.is_empty()) => {
            Err(format!(
                "`run_tests`: {} test suites ({}) cannot run as one batch; pass `suite`",
                many.len(),
                names()
            ))
        }
        many => Ok((
            None,
            Some(CommandBatch {
                commands: many
                    .iter()
                    .filter_map(|s| {
                        let (program, args) = s.command.split_first()?;
                        Some((program.clone(), args.to_vec()))
                    })
                    .collect(),
                fail_fast: true,
            }),
        )),
    }
}

fn parse_command_batch(params: &Value) -> Result<Option<CommandBatch>, String> {
    let Some(commands) = params.get("commands") else {
        return Ok(None);
    };
    if ["command", "args", "suite"]
        .iter()
        .any(|key| params.get(key).is_some())
    {
        return Err(
            "`run_tests`: `commands` is exclusive with `command`, `args` and `suite`".into(),
        );
    }
    if params.get("record_runtime_edges").and_then(Value::as_bool) == Some(true) {
        return Err("`run_tests`: `commands` cannot record runtime edges".into());
    }
    let commands = commands
        .as_array()
        .filter(|commands| (1..=16).contains(&commands.len()))
        .ok_or("`run_tests`: `commands` must contain 1 to 16 command arrays")?;
    let commands = commands
        .iter()
        .enumerate()
        .map(|(index, command)| {
            let words = command
                .as_array()
                .and_then(|words| words.iter().map(Value::as_str).collect::<Option<Vec<_>>>());
            let (program, args) = words
                .as_deref()
                .and_then(<[_]>::split_first)
                .filter(|(program, args)| {
                    !program.trim().is_empty()
                        && !program.contains('\0')
                        && args.iter().all(|arg| !arg.contains('\0'))
                })
                .ok_or_else(|| {
                    format!("`run_tests`: `commands` entry {index} must contain a non-empty program and string arguments without NUL")
                })?;
            Ok((
                (*program).to_string(),
                args.iter().map(|arg| (*arg).to_string()).collect(),
            ))
        })
        .collect::<Result<_, String>>()?;
    let fail_fast = params
        .get("fail_fast")
        .map_or(Some(true), Value::as_bool)
        .ok_or("`run_tests`: `fail_fast` must be a boolean")?;
    Ok(Some(CommandBatch {
        commands,
        fail_fast,
    }))
}

impl McpServer {
    /// Phase A of the `run_tests` tool: parse `params`, apply `impacted_only`, resolve the open
    /// tx (`tx_id`) or the committed `ref` / commit id (default `main`) and plan the workspace.
    pub fn prepare_run_tests(
        &self,
        store: &mut dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        params: &Value,
    ) -> Result<PreparedTestRun, String> {
        let ref_name = str_param(params, "ref").unwrap_or("main");
        let batch = parse_command_batch(params)?;
        let mut command = str_param(params, "command").unwrap_or_default().to_string();
        let tx_id = params.get("tx_id").and_then(Value::as_u64);
        let timeout_ms = params.get("timeout_ms").and_then(Value::as_u64);
        let max_out = params.get("max_output_bytes").and_then(Value::as_u64);
        let mut args = string_list(params, "args")?.unwrap_or_default();
        let mode = ProjectionMode::parse(str_param(params, "projection"))?;
        let impacted_only = params
            .get("impacted_only")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let suite = match str_param(params, "suite") {
            None => None,
            Some(_) if !command.is_empty() => {
                return Err("`run_tests`: pass `suite` or `command`, not both".into());
            }
            Some(name) => {
                let (resolved, command_words) =
                    match self.resolve_test_suite(store, tx_id, ref_name, name) {
                        Ok(suite) => {
                            let words = suite.command.clone();
                            (Some(suite), words)
                        }
                        Err(error @ crate::repo_config::SuiteError::Unknown { .. })
                            if params["sgp_cargo_suite_fallback"] == true =>
                        {
                            let fallback = crate::sgp::cargo_suite_fallback(name)
                                .ok_or_else(|| error.to_string())?;
                            (None, fallback.into_iter().map(str::to_owned).collect())
                        }
                        Err(error) => return Err(error.to_string()),
                    };
                let mut words = command_words.into_iter();
                command = words.next().unwrap_or_default();
                let mut full: Vec<String> = words.collect();
                full.append(&mut args);
                args = full;
                resolved
            }
        };
        // #298: neither `command`, `commands` nor `suite`: run the checkout's own suites.
        let (suite, batch) = if batch.is_none() && suite.is_none() && command.is_empty() {
            let (one, many) = default_test_run(self, store, tx_id, ref_name)?;
            if let Some((program, rest)) = one.as_ref().and_then(|s| s.command.split_first()) {
                command.clone_from(program);
                let mut full = rest.to_vec();
                full.append(&mut args);
                args = full;
            }
            (one, many)
        } else {
            (suite, batch)
        };
        if let Some(first) = batch.as_ref().and_then(|batch| batch.commands.first()) {
            (command, args) = first.clone();
        }
        let mut spec = TestRunSpec::new(command, args, timeout_ms, max_out);
        if let Some(suite) = &suite {
            spec.env.clone_from(&suite.env);
            spec.cwd.clone_from(&suite.cwd);
        }
        spec.sandbox = {
            use crate::repo_config::snapshot;
            let loaded = if let Some(tx_id) = tx_id {
                self.commit_engine()
                    .active_tx(tx_id)
                    .and_then(|tx| snapshot::load_in_tx(store, tx).ok().flatten())
            } else {
                Self::resolve_commit(store, ref_name)
                    .ok()
                    .and_then(|c| snapshot::load(store, &c.snapshot_id).ok().flatten())
            };
            loaded.map(|c| c.sandbox).unwrap_or_default()
        };
        let deps_branch = tx_id
            .and_then(|id| {
                self.commit_engine()
                    .active_tx(id)
                    .map(|tx| tx.target_ref.as_str())
            })
            .unwrap_or(ref_name);
        let deps_ws = crate::deps::workspace_dir(
            &crate::deps::default_work_dir(self.repo_root()),
            deps_branch,
        );
        if deps_ws.is_dir() {
            spec.deps_workspace = Some(deps_ws);
        }
        let (spec, impact) = if batch.is_some() && impacted_only {
            (
                spec,
                full_run("compound test runs execute each command in full"),
            )
        } else {
            self.impacted_run_spec(store, adapter, tx_id, impacted_only, spec, suite.as_ref())?
        };
        let target = match tx_id {
            Some(tx_id) => RunTarget::Staged {
                tx_id,
                plan: self.plan_staged_run(store, tx_id, mode)?,
            },
            None => RunTarget::Committed {
                commit: Self::resolve_commit(store, ref_name)?,
                mode,
            },
        };
        let mut run = prepare_tests(store, self.repo_root(), target, spec)?.with_impact(impact);
        run.batch = batch;
        Ok(run)
    }

    /// `run_tests(suite: name)` (#142): the `[tests.<name>]` suite of the `sace.toml` the run
    /// targets (the open tx's view, else `ref_name`'s head), overlaid by the repo's `local.toml`.
    fn resolve_test_suite(
        &self,
        store: &dyn ObjectStore,
        tx_id: Option<u64>,
        ref_name: &str,
        name: &str,
    ) -> Result<crate::repo_config::ResolvedSuite, crate::repo_config::SuiteError> {
        use crate::repo_config::snapshot;
        let config = if let Some(tx_id) = tx_id {
            let tx = self
                .commit_engine()
                .active_tx(tx_id)
                .ok_or_else(|| format!("tx not found: {tx_id}"))?;
            snapshot::load_in_tx(store, tx)
        } else {
            let commit = Self::resolve_commit(store, ref_name)?;
            snapshot::load(store, &commit.snapshot_id)
        }
        .map_err(|e| format!("`run_tests(suite)`: {e}"))?
        .unwrap_or_default();
        let local = self.local_config()?;
        // Never the host environment: `config` may be an uncommitted draft (#142 review).
        config.resolve_suite(name, local.as_ref())
    }

    /// Phase A of a lock-free `run_tests` `tools/call` for `session_id` (`sace-server`): plan
    /// the run and deliver the session's stale-contract warnings now, under the caller's locks.
    /// The caller then releases them and calls [`RunTestsCall::finish`].
    pub fn begin_run_tests(
        &mut self,
        store: &mut dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        session_id: &str,
        params: &Value,
    ) -> RunTestsCall {
        let run = self.prepare_run_tests(store, adapter, params);
        let ref_name = str_param(params, "ref").unwrap_or("main");
        let warnings = Self::head_snapshot_id(store, ref_name)
            .map(|snap_id| {
                self.session_cursor(session_id).on_tool_call_store_for_ref(
                    store,
                    adapter,
                    ref_name,
                    &snap_id,
                    &BTreeSet::new(),
                )
            })
            .unwrap_or_default();
        RunTestsCall { run, warnings }
    }
}

impl RunTestsCall {
    /// Build into `dir` unless the spec names its own `CARGO_TARGET_DIR` (a no-op on a refused
    /// call): `sace-server` gives each concurrent Cargo run its test slot's private target dir.
    #[must_use]
    pub fn with_cargo_target_dir(mut self, dir: &Path) -> Self {
        self.run = self.run.map(|run| run.with_cargo_target_dir(dir));
        self
    }

    /// Run in the stable workspace `dir` ([`PreparedTestRun::with_workspace_slot`]; a no-op on
    /// a refused call): `sace-server` gives each Cargo test slot its own, so repeated Cargo runs
    /// keep the same absolute paths and stay incremental.
    #[must_use]
    pub fn with_workspace_slot(mut self, dir: &Path) -> Self {
        self.run = self.run.map(|run| run.with_workspace_slot(dir));
        self
    }

    /// Phase B: run the prepared command (no store, no lock) and build exactly the
    /// [`ToolResponse`] that [`McpServer::handle`] returns for `run_tests`.
    pub fn finish(self, adapter: &dyn LanguageAdapter) -> ToolResponse {
        let outcome = self.run.and_then(|run| run.run(adapter)).and_then(to_json);
        let (ok, result) = match outcome {
            Ok(result) => (true, result),
            Err(msg) => (false, json!({ "error": msg })),
        };
        ToolResponse {
            ok,
            warnings: self.warnings,
            result,
        }
    }
}

/// A `run_tests` tool call after Phase A ([`McpServer::begin_run_tests`]): the prepared run (or
/// the validation error) plus the caller's piggybacked stale-contract warnings. It holds no store
/// and no server borrow, so [`RunTestsCall::finish`] runs the command with every lock released.
#[derive(Debug)]
pub struct RunTestsCall {
    run: Result<PreparedTestRun, String>,
    warnings: WarningDelivery,
}

/// Mutable build-output / tool-cache directory names (`cargo`, `tsc`, bundlers, Next / Nuxt,
/// Turborepo, Parcel, coverage reporters, `CPython`, `pytest`, the Nx cache, Gradle's project
/// cache, `SwiftPM` / Xcode build products, test-result reporters). In a mirrored directory,
/// a build-output tree is isolated from `repo_root`. Committed regular inputs below these
/// directories are copied from Git. Delta mode can also seed a small independent copy of an
/// output tree in an unchanged package when that tree has no committed inputs.
pub const BUILD_OUTPUT_DIRS: &[&str] = &[
    "target",
    "dist",
    "build",
    "out",
    ".next",
    ".nuxt",
    ".turbo",
    ".parcel-cache",
    "coverage",
    "__pycache__",
    ".pytest_cache",
    ".nx",
    ".gradle",
    ".build",
    ".lake",
    "DerivedData",
    "test-results",
];

/// Persistent `CARGO_TARGET_DIR` every `run_tests` command builds into (unless its spec names a
/// safe one of its own): never inside `repo_root` (nor the ephemeral workspace, so repeated runs
/// stay incremental).
///
/// - `SACE_CARGO_TARGET_DIR` (opt-in WARM dir, shared verbatim across processes and restarts;
///   Cargo's own build-directory lock serializes concurrent builds into it), then the legacy
///   `SACE_TEST_TARGET_DIR`, each used only when [`warm_cargo_target_dir`] accepts it (absolute,
///   no `..`, outside `repo_root`);
/// - else the per-repo, per-process default [`per_process_target_dir`] under the system temp dir,
///   scoped by PID so concurrent `sace-mcp` processes never overwrite each other's test binaries.
#[must_use]
pub fn isolated_cargo_target_dir(repo_root: Option<&Path>) -> PathBuf {
    warm_cargo_target_dir(
        std::env::var_os("SACE_CARGO_TARGET_DIR").as_deref(),
        repo_root,
    )
    .or_else(|| {
        warm_cargo_target_dir(
            std::env::var_os("SACE_TEST_TARGET_DIR").as_deref(),
            repo_root,
        )
    })
    .unwrap_or_else(|| per_process_target_dir(repo_root, std::process::id()))
}

/// The `CARGO_TARGET_DIR` a run of `spec` builds into: the spec's own (its last non-empty
/// `CARGO_TARGET_DIR` env entry, e.g. a `sace-server` test slot's private dir) when it names one
/// that [`target_dir_outside_repo`] accepts, else [`isolated_cargo_target_dir`] (the warm
/// `SACE_CARGO_TARGET_DIR` when configured). A spec dir inside `repo_root` (or relative, or with
/// `..`) is ignored, so no `run_tests` build ever writes into the real repository.
#[must_use]
pub fn cargo_target_dir(spec: &TestRunSpec, repo_root: Option<&Path>) -> PathBuf {
    spec.env
        .iter()
        .rev()
        .find(|(key, value)| {
            !value.is_empty()
                && (key == "CARGO_TARGET_DIR"
                    || (cfg!(windows) && key.eq_ignore_ascii_case("CARGO_TARGET_DIR")))
        })
        .map(|(_, v)| PathBuf::from(v))
        .filter(|dir| target_dir_outside_repo(dir, repo_root))
        .unwrap_or_else(|| isolated_cargo_target_dir(repo_root))
}

/// Persistent per-repo, per-package, per-process `SwiftPM` scratch directory (the `.build/`
/// replacement, `--scratch-path`) every `run_tests` `swift build` / `swift test` / `swift run`
/// builds into: under the system temp dir, never inside `repo_root` (nor the ephemeral workspace,
/// so repeated runs stay incremental) and scoped like [`isolated_cargo_target_dir`] by repo and
/// PID, plus the `--package-path` it builds (`""`: the workspace root).
#[must_use]
pub fn isolated_swift_scratch_dir(repo_root: Option<&Path>, package_path: &str) -> PathBuf {
    let repo = repo_root.map_or_else(
        || "no-repo-root".to_string(),
        |r| r.to_string_lossy().to_string(),
    );
    let hash = sace_model::sha256_hex(format!("{repo}\0{package_path}").as_bytes());
    std::env::temp_dir().join("sace-test-swift").join(format!(
        "{}-p{}",
        &hash[..16],
        std::process::id()
    ))
}

/// Persistent per-repo directory a `run_tests` child uses for Go variable `key` (one of
/// [`GO_CACHE_VARS`]) when the inherited location lies inside `repo_root`: under the system temp
/// dir, shared across processes (Go's caches are safe for concurrent use), so repeated runs stay
/// incremental and no `go` command ever writes into the real repository.
#[must_use]
pub fn isolated_go_dir(repo_root: Option<&Path>, key: &str) -> PathBuf {
    let repo = repo_root.map_or_else(
        || "no-repo-root".to_string(),
        |r| r.to_string_lossy().to_string(),
    );
    let hash = sace_model::sha256_hex(repo.as_bytes());
    std::env::temp_dir()
        .join("sace-test-go")
        .join(&hash[..16])
        .join(key.to_ascii_lowercase())
}

/// The `PATH` the child resolves its command with: the spec's own, else the server's.
pub(super) fn child_path_var(spec: &TestRunSpec) -> Option<std::ffi::OsString> {
    exec::spec_env_value(spec, "PATH")
        .map(std::ffi::OsString::from)
        .or_else(|| std::env::var_os("PATH"))
}

/// Whether `program` names an existing file: a path (relative ones against `cwd`), or a bare
/// name found in one of `path_var`'s directories (with Windows `PATHEXT` resolution, #222 L1).
pub(super) fn program_resolves(
    program: &str,
    cwd: &Path,
    path_var: Option<&std::ffi::OsStr>,
) -> bool {
    let project = program
        .contains(['/', '\\'])
        .then(|| sace_host::ProjectBins::only(cwd));
    sace_host::find_program(
        program,
        project,
        path_var,
        std::env::var("PATHEXT").ok().as_deref(),
        cfg!(windows),
        Path::is_file,
    )
    .is_some()
}

/// Outcome of planning `run_tests(impacted_only: true)`: copied into the
/// [`TestRunReport`] (`impacted_tests`, `impact_note`) by [`ImpactRun::finish`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ImpactRun {
    /// Impacted test names the appended filters select (`None`: the full command ran).
    pub tests: Option<Vec<String>>,
    /// Why the run was narrowed, or why it was NOT (fallback, unknown runner, no tests).
    pub note: Option<String>,
}

impl ImpactRun {
    /// Record this plan's outcome on `report`.
    pub fn finish(self, mut report: TestRunReport) -> TestRunReport {
        report.impact_selection = self.note.as_ref().map(|_| {
            if self.tests.is_some() {
                "narrowed"
            } else {
                "full_run"
            }
        });
        report.impacted_tests = self.tests;
        report.impact_note = self.note;
        report
    }
}

/// `RUSTFLAGS` for opt-in fast Rust dev builds in `run_tests`, or `None` (leave the environment
/// untouched) when neither knob is set. OFF by default, so stable toolchains never break.
///
/// Set on the SERVER process (every `run_tests` command, also `sh -c "cargo test"`, inherits
/// the result; `existing` is the server's own `RUSTFLAGS`, kept first):
/// - `SACE_RS_FAST_LINK=lld | mold | wild`: link with that linker (`-C link-arg=-fuse-ld=lld` /
///   `-fuse-ld=mold`, `-C link-arg=--ld-path=wild`). The linker must be installed (`lld` on
///   macOS: `brew install lld`, providing `ld64.lld`). Other values are ignored.
/// - `SACE_RS_CODEGEN_BACKEND=cranelift`: `-Zcodegen-backend=cranelift` (NIGHTLY only: needs
///   `rustup component add rustc-codegen-cranelift-preview --toolchain nightly` and a nightly
///   `cargo +nightly test` command). Other values are ignored.
///
/// A non-empty `RUSTFLAGS` overrides `[build] rustflags` from `.cargo/config.toml` (this repo
/// sets none), and changing it rebuilds the per-process `CARGO_TARGET_DIR` once.
pub fn fast_rust_flags(
    fast_link: Option<&str>,
    codegen_backend: Option<&str>,
    existing: Option<&str>,
) -> Option<String> {
    let mut flags: Vec<&str> = Vec::new();
    match fast_link.map(str::trim) {
        Some("lld") => flags.push("-C link-arg=-fuse-ld=lld"),
        Some("mold") => flags.push("-C link-arg=-fuse-ld=mold"),
        Some("wild") => flags.push("-C link-arg=--ld-path=wild"),
        _ => {}
    }
    if codegen_backend.map(str::trim) == Some("cranelift") {
        flags.push("-Zcodegen-backend=cranelift");
    }
    if flags.is_empty() {
        return None;
    }
    let mut out: Vec<&str> = existing
        .map(str::trim)
        .filter(|e| !e.is_empty())
        .into_iter()
        .collect();
    out.extend(flags);
    Some(out.join(" "))
}

/// Upper bound of the opt-in `run_tests` timeout ceiling (`SACE_RUN_TESTS_MAX_TIMEOUT_MS`): the
/// default ceiling stays [`MAX_TIMEOUT_MS`].
pub const HARD_MAX_TIMEOUT_MS: u64 = 3_600_000;

/// Default cap on untouched `repo_root` files one run places into its touched dirs (copied,
/// cloned and hard-linked); raise it with `SACE_RUN_TESTS_MAX_SCAFFOLD_FILES`.
pub const DEFAULT_MAX_SCAFFOLD_FILES: usize = 50_000;

/// Default cap on bytes one run copies into its touched dirs (copied + cloned, 512 MiB); raise it
/// with `SACE_RUN_TESTS_MAX_SCAFFOLD_BYTES`.
pub const DEFAULT_MAX_SCAFFOLD_BYTES: u64 = 512 * 1024 * 1024;

/// Upper bound of an opt-in `SACE_RUN_TESTS_MAX_SCAFFOLD_FILES`.
pub const HARD_MAX_SCAFFOLD_FILES: usize = 5_000_000;

/// Upper bound of an opt-in `SACE_RUN_TESTS_MAX_SCAFFOLD_BYTES` (64 GiB).
pub const HARD_MAX_SCAFFOLD_BYTES: u64 = 64 * 1024 * 1024 * 1024;

/// Per-run caps on the sparse overlay's scaffold: untouched `repo_root` files placed into touched
/// dirs. A run that would exceed either cap is refused (the scratch dir is removed) instead of
/// copying an unbounded slice of a monorepo.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScaffoldCaps {
    /// Max files placed (copied + cloned + hard-linked).
    pub max_files: usize,
    /// Max bytes copied (copied + cloned; hard links cost no bytes).
    pub max_bytes: u64,
}

impl Default for ScaffoldCaps {
    fn default() -> Self {
        Self {
            max_files: DEFAULT_MAX_SCAFFOLD_FILES,
            max_bytes: DEFAULT_MAX_SCAFFOLD_BYTES,
        }
    }
}

/// `RUSTC_WRAPPER` policy for `run_tests` children (`SACE_RUSTC_WRAPPER`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum RustcWrapper {
    /// Pass the server's own `RUSTC_WRAPPER` through unchanged (and re-export a
    /// `CARGO_BUILD_RUSTC_WRAPPER` the `CARGO_*` scrub would otherwise drop).
    #[default]
    Inherit,
    /// Build through this wrapper (e.g. `sccache`): a bare program name or an absolute path.
    Set(String),
    /// Build without any wrapper, even one the server inherited.
    Disable,
}

impl RustcWrapper {
    /// Parse `SACE_RUSTC_WRAPPER`: unset / empty inherits, `off` / `none` / `0` / `false`
    /// disables, a safe program ([`safe_rustc_wrapper`]) is used verbatim, anything else (a
    /// relative path, whitespace, control characters) is ignored and inherits.
    #[must_use]
    pub fn parse(raw: Option<&str>) -> Self {
        let Some(value) = raw.map(str::trim).filter(|v| !v.is_empty()) else {
            return Self::Inherit;
        };
        if matches!(
            value.to_ascii_lowercase().as_str(),
            "off" | "none" | "0" | "false"
        ) {
            Self::Disable
        } else if safe_rustc_wrapper(value) {
            Self::Set(value.to_string())
        } else {
            Self::Inherit
        }
    }
}

/// Operator knobs every `run_tests` run honours, read from the environment
/// ([`TestRunConfig::from_env`]); the defaults are the conservative built-in bounds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TestRunConfig {
    /// Scaffold caps (`SACE_RUN_TESTS_MAX_SCAFFOLD_FILES` / `SACE_RUN_TESTS_MAX_SCAFFOLD_BYTES`).
    pub scaffold: ScaffoldCaps,
    /// Ceiling for a requested `timeout_ms` (`SACE_RUN_TESTS_MAX_TIMEOUT_MS`, clamped to
    /// `MIN_TIMEOUT_MS..=HARD_MAX_TIMEOUT_MS`; default [`MAX_TIMEOUT_MS`]).
    pub max_timeout_ms: u64,
    /// Timeout applied when a caller omits `timeout_ms` (`SACE_RUN_TESTS_DEFAULT_TIMEOUT_MS`;
    /// default [`DEFAULT_TIMEOUT_MS`]); a spec always clamps it to `MIN_TIMEOUT_MS..=` the
    /// ceiling, so it can never exceed `max_timeout_ms`.
    pub default_timeout_ms: u64,
    /// `RUSTC_WRAPPER` policy (`SACE_RUSTC_WRAPPER`).
    pub rustc_wrapper: RustcWrapper,
    /// Per-slot Cargo target-directory disk cap in bytes (`SACE_TEST_SLOT_MAX_BYTES`; default
    /// [`DEFAULT_TEST_SLOT_MAX_BYTES`]).
    pub slot_target_max_bytes: u64,
}

impl Default for TestRunConfig {
    fn default() -> Self {
        Self {
            scaffold: ScaffoldCaps::default(),
            max_timeout_ms: MAX_TIMEOUT_MS,
            default_timeout_ms: DEFAULT_TIMEOUT_MS,
            rustc_wrapper: RustcWrapper::Inherit,
            slot_target_max_bytes: DEFAULT_TEST_SLOT_MAX_BYTES,
        }
    }
}

impl TestRunConfig {
    /// Read the knobs from the process environment (see [`TestRunConfig::from_lookup`]).
    #[must_use]
    pub fn from_env() -> Self {
        Self::from_lookup(|key| std::env::var(key).ok())
    }

    /// Read the knobs through `get`: unset, empty, zero or unparsable values keep the
    /// conservative default; numbers may use `_` separators and are clamped to the hard bounds
    /// ([`HARD_MAX_SCAFFOLD_FILES`], [`HARD_MAX_SCAFFOLD_BYTES`], [`HARD_MAX_TIMEOUT_MS`]).
    #[must_use]
    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Self {
        let defaults = Self::default();
        let num = |key: &str| {
            get(key)
                .and_then(|v| v.trim().replace('_', "").parse::<u64>().ok())
                .filter(|n| *n > 0)
        };
        let max_files =
            num("SACE_RUN_TESTS_MAX_SCAFFOLD_FILES").map_or(defaults.scaffold.max_files, |n| {
                usize::try_from(n)
                    .unwrap_or(usize::MAX)
                    .min(HARD_MAX_SCAFFOLD_FILES)
            });
        let max_bytes = num("SACE_RUN_TESTS_MAX_SCAFFOLD_BYTES")
            .map_or(defaults.scaffold.max_bytes, |n| {
                n.min(HARD_MAX_SCAFFOLD_BYTES)
            });
        let max_timeout_ms = num("SACE_RUN_TESTS_MAX_TIMEOUT_MS")
            .map_or(defaults.max_timeout_ms, |n| {
                n.clamp(MIN_TIMEOUT_MS, HARD_MAX_TIMEOUT_MS)
            });
        // Honoured when a caller omits `timeout_ms`, so a raised ceiling is actually usable
        // without every agent passing `timeout_ms` (#97); never above the ceiling.
        let default_timeout_ms = num("SACE_RUN_TESTS_DEFAULT_TIMEOUT_MS")
            .map_or(defaults.default_timeout_ms, |n| {
                n.clamp(MIN_TIMEOUT_MS, max_timeout_ms)
            });
        Self {
            scaffold: ScaffoldCaps {
                max_files,
                max_bytes,
            },
            max_timeout_ms,
            default_timeout_ms,
            rustc_wrapper: RustcWrapper::parse(get("SACE_RUSTC_WRAPPER").as_deref()),
            slot_target_max_bytes: num("SACE_TEST_SLOT_MAX_BYTES")
                .unwrap_or(defaults.slot_target_max_bytes),
        }
    }
}

/// The default isolated target dir of `repo_root` for process `pid`:
/// `<scratch>/sace-t/<sha256(repo_root)[..8]>-p<pid>` under [`scratch_base_dir`]. Compact
/// (issue #282: it prefixes every test-slot workspace, so it counts against Windows' `MAX_PATH`);
/// [`crate::scratch_gc`] also still reaps the legacy `sace-test-target/<16 hex>-p<pid>` dirs.
#[must_use]
pub fn per_process_target_dir(repo_root: Option<&Path>, pid: u32) -> PathBuf {
    per_process_target_dir_in(&scratch_base_dir(), repo_root, pid)
}

/// [`per_process_target_dir`] under an explicit scratch `base`.
#[must_use]
pub fn per_process_target_dir_in(base: &Path, repo_root: Option<&Path>, pid: u32) -> PathBuf {
    let key = repo_root.map_or_else(
        || "no-repo-root".to_string(),
        |r| r.to_string_lossy().to_string(),
    );
    let hash = sace_model::sha256_hex(key.as_bytes());
    let short = hash.get(..TARGET_HASH_LEN).unwrap_or(hash.as_str());
    base.join(crate::scratch_gc::TARGET_ROOT)
        .join(format!("{short}-p{pid}"))
}

/// Hex digits of the repo hash in a [`per_process_target_dir`] name.
pub const TARGET_HASH_LEN: usize = 8;

/// Prefix of a cold test slot's staging sibling (`<slot parent>/.st-<pid>-<seq>`).
pub const SLOT_STAGING_PREFIX: &str = ".st";

/// A configured warm `CARGO_TARGET_DIR` (`raw`, e.g. `SACE_CARGO_TARGET_DIR`) when it is safe to
/// build into: non-empty and [`target_dir_outside_repo`]. `None` (fall back to the isolated
/// default) otherwise, so a misconfigured value can never point builds into `repo_root`.
#[must_use]
pub fn warm_cargo_target_dir(
    raw: Option<&std::ffi::OsStr>,
    repo_root: Option<&Path>,
) -> Option<PathBuf> {
    let dir = PathBuf::from(raw.filter(|d| !d.is_empty())?);
    target_dir_outside_repo(&dir, repo_root).then_some(dir)
}

/// `true` when `dir` is absolute, has no `..` component and lies outside `repo_root`, both
/// lexically and after resolving symlinks (its nearest existing ancestor is canonicalized, so an
/// alias that resolves into `repo_root` is refused too). Always `true` without a `repo_root`
/// for an absolute, `..`-free `dir`.
#[must_use]
pub fn target_dir_outside_repo(dir: &Path, repo_root: Option<&Path>) -> bool {
    if !dir.is_absolute()
        || dir
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return false;
    }
    let Some(root) = repo_root else {
        return true;
    };
    if dir.starts_with(root) {
        return false;
    }
    let root_real = sace_host::canonical_plain(root).unwrap_or_else(|_| root.to_path_buf());
    let dir_real = dir
        .ancestors()
        .find_map(|a| {
            let rest = dir.strip_prefix(a).ok()?;
            sace_host::canonical_plain(a)
                .ok()
                .map(|real| real.join(rest))
        })
        .unwrap_or_else(|| dir.to_path_buf());
    !dir_real.starts_with(&root_real)
}

/// `true` when `value` is a safe `RUSTC_WRAPPER`: one program (no whitespace, control characters
/// or leading `-`) that is either a bare name resolved through `PATH` (`sccache`) or an absolute,
/// `..`-free path. A relative path is refused: it would resolve inside the scratch workspace,
/// i.e. against snapshot content.
#[must_use]
pub fn safe_rustc_wrapper(value: &str) -> bool {
    if value.is_empty()
        || value.starts_with('-')
        || value.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return false;
    }
    let path = Path::new(value);
    if !value.contains(['/', '\\']) {
        return true;
    }
    path.is_absolute()
        && !path
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
}

/// What delta-syncing a staged run into a stable test-slot workspace did
/// ([`materialize_slot`]).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct SlotSync {
    /// Files byte-identical to the slot's copy, left untouched (same inode, same mtime).
    pub unchanged_files: usize,
    /// New or changed files placed as fresh inodes (mtime: now).
    pub written_files: usize,
    /// Symlinks (re)created because they were new or pointed elsewhere.
    pub relinked: usize,
    /// Stale entries removed: left by an earlier run, or created by its command.
    pub removed_entries: usize,
    /// `warm` when only this run's delta was applied IN PLACE over the slot's last successful
    /// run (issue #216), keeping every untouched file and link the slot still held unchanged;
    /// `cold` when the whole overlay was staged and synced into the slot.
    pub state: &'static str,
    /// Untouched `repo_root` files of touched dirs a warm slot already held unchanged: kept,
    /// NOT copied (not in the report's `copied_files` / `cloned_files`).
    pub reused_files: usize,
    pub reused_bytes: u64,
    /// Untouched directories (and `repo_root` symlinks) a warm slot already held as links:
    /// kept, NOT relinked (not in the report's `linked_dirs`; on Windows, no `mklink /J`).
    pub reused_links: usize,
}

impl SlotSync {
    /// Make the real directory `to` hold exactly what the staged directory `from` holds, never
    /// following a link on either side: stale entries of `to` are removed, byte-identical files
    /// are kept as they are (inode and mtime), every other file is placed as a fresh inode
    /// ([`place_fresh`]), links are recreated verbatim and real subdirectories recurse. Entries
    /// moved out of `from` are gone from it afterwards.
    fn sync_dir(&mut self, from: &Path, to: &Path) -> Result<(), String> {
        let mut wanted: BTreeMap<std::ffi::OsString, fs::Metadata> = BTreeMap::new();
        for ent in fs::read_dir(from).map_err(|e| format!("readdir {}: {e}", from.display()))? {
            let ent = ent.map_err(|e| format!("readdir {}: {e}", from.display()))?;
            let path = ent.path();
            let meta =
                fs::symlink_metadata(&path).map_err(|e| format!("stat {}: {e}", path.display()))?;
            wanted.insert(ent.file_name(), meta);
        }
        for ent in fs::read_dir(to).map_err(|e| format!("readdir {}: {e}", to.display()))? {
            let ent = ent.map_err(|e| format!("readdir {}: {e}", to.display()))?;
            if !wanted.contains_key(&ent.file_name()) {
                warm_slot::remove_entry(&ent.path())?;
                self.removed_entries += 1;
            }
        }
        for (name, meta) in &wanted {
            let (src, dst) = (from.join(name), to.join(name));
            let have = fs::symlink_metadata(&dst).ok();
            if meta.is_dir() {
                if !have.as_ref().is_some_and(fs::Metadata::is_dir) {
                    if have.is_some() {
                        warm_slot::remove_entry(&dst)?;
                        self.removed_entries += 1;
                    }
                    fs::create_dir(&dst).map_err(|e| path_error("mkdir", &dst, &e))?;
                }
                self.sync_dir(&src, &dst)?;
            } else if meta.file_type().is_symlink() {
                let target =
                    fs::read_link(&src).map_err(|e| format!("readlink {}: {e}", src.display()))?;
                let same = have.as_ref().is_some_and(|h| h.file_type().is_symlink())
                    && fs::read_link(&dst).is_ok_and(|t| t == target);
                if !same {
                    if have.is_some() {
                        warm_slot::remove_entry(&dst)?;
                    }
                    fs::rename(&src, &dst).map_err(|e| path_error("rename", &dst, &e))?;
                    self.relinked += 1;
                }
            } else if meta.is_file() {
                let unchanged = have.as_ref().is_some_and(|h| {
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt as _;
                        if ((h.permissions().mode() ^ meta.permissions().mode()) & 0o111) != 0 {
                            return false;
                        }
                    }
                    h.is_file() && same_file_bytes(&src, meta, &dst, h)
                });
                if unchanged {
                    self.unchanged_files += 1;
                } else {
                    if have.is_some() {
                        warm_slot::remove_entry(&dst)?;
                    }
                    place_fresh(&src, &dst, meta)?;
                    self.written_files += 1;
                }
            }
        }
        Ok(())
    }
}

impl RunTestsCall {
    /// Set `key=value` in the command's environment unless this run already sets `key`
    /// (server-side resource caps such as a JVM heap limit, issue #101).
    #[must_use]
    pub fn with_default_env(mut self, key: &str, value: &str) -> Self {
        if let Ok(run) = &mut self.run
            && !run.spec.env.iter().any(|(set, _)| set == key)
        {
            run.spec.env.push((key.to_string(), value.to_string()));
        }
        self
    }
}

/// Warm state of ONE stable workspace slot (issue #216): the manifest of what the slot's last
/// successful materialization placed (keyed by path relative to the workspace), so the next run
/// on the slot applies only its delta IN PLACE ([`materialize_slot`]) instead of re-staging the
/// whole overlay and byte-comparing it. A cheap shared handle: the slot's owner keeps one per
/// workspace directory and, like the directory itself, hands it to one run at a time.
#[derive(Debug, Clone, Default)]
pub struct WarmSlot(std::sync::Arc<std::sync::Mutex<Option<warm_slot::SlotManifest>>>);

impl WarmSlot {
    /// Whether the next run on this slot applies only its delta (a manifest is recorded).
    pub fn is_warm(&self) -> bool {
        self.manifest().is_some()
    }

    fn manifest(&self) -> std::sync::MutexGuard<'_, Option<warm_slot::SlotManifest>> {
        // The manifest is only ever replaced whole: a panicked holder leaves a consistent one.
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Take the manifest out (`None`: no successful run yet, or the last one failed part-way).
    fn take(&self) -> Option<warm_slot::SlotManifest> {
        self.manifest().take()
    }

    fn store(&self, manifest: warm_slot::SlotManifest) {
        *self.manifest() = Some(manifest);
    }
}

/// [`PreparedTestRun`] seen through its warm-slot builder (issue #216).
type PreparedWarmRun = PreparedTestRun;

impl PreparedWarmRun {
    /// [`Self::with_workspace_slot`] with the slot's [`WarmSlot`] state (issue #216): once a run
    /// on `dir` succeeded, the next one applies only its delta in place, keeping every untouched
    /// file and link the slot still holds unchanged, instead of re-staging the whole overlay
    /// ([`materialize_slot`]). `warm` must be `dir`'s own state, held exclusively with it.
    #[must_use]
    pub fn with_warm_workspace_slot(mut self, dir: &Path, warm: &WarmSlot) -> Self {
        self.workspace_slot = Some(dir.to_path_buf());
        self.warm_slot = Some(warm.clone());
        self
    }
}

/// [`RunTestsCall`] seen through its `sace-server` slot helpers (issue #216).
type SlottedRunTestsCall = RunTestsCall;

impl SlottedRunTestsCall {
    /// [`PreparedTestRun::with_warm_workspace_slot`] (a no-op on a refused call): `sace-server`
    /// runs every `run_tests` in its slot's warm stable workspace.
    #[must_use]
    pub fn with_warm_workspace_slot(mut self, dir: &Path, warm: &WarmSlot) -> Self {
        self.run = self.run.map(|run| run.with_warm_workspace_slot(dir, warm));
        self
    }

    /// Every program and argument this call runs (nothing on a refused call): the resolved
    /// command and its args (a `suite`'s command too), or every entry of a compound `commands`
    /// run. `sace-server` classifies the run by them, so `suite: "rust"` is a Cargo run.
    pub fn command_words(&self) -> impl Iterator<Item = &str> {
        let run = self.run.as_ref().ok();
        let single = run.filter(|run| run.batch.is_none()).map(|run| {
            std::iter::once(run.spec.command.as_str())
                .chain(run.spec.args.iter().map(String::as_str))
        });
        let batch = run
            .and_then(|run| run.batch.as_ref())
            .into_iter()
            .flat_map(|batch| batch.commands.iter())
            .flat_map(|(program, args)| {
                std::iter::once(program.as_str()).chain(args.iter().map(String::as_str))
            });
        single.into_iter().flatten().chain(batch)
    }
}

/// Default per-slot Cargo target-directory disk cap (4 GiB, issue #301). When a test slot's
/// target directory exceeds this budget between runs, SACE prunes `debug/deps` (and resets the
/// slot's target directory if it is still over budget) so long-running daemons cannot fill `/tmp`
/// with stale incremental artifacts. Override with `SACE_TEST_SLOT_MAX_BYTES`.
pub const DEFAULT_TEST_SLOT_MAX_BYTES: u64 = 4 * 1024 * 1024 * 1024;

/// Result of enforcing [`TestRunConfig::slot_target_max_bytes`] on a Cargo target directory
/// between runs (issue #301).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetPruneAction {
    /// Target directory does not exist (or is not a real directory).
    NotPresent,
    /// Target directory is within the configured byte budget.
    UnderBudget { bytes: u64 },
    /// Pruned `<target_dir>/debug/deps` to bring the directory back within budget.
    PrunedDeps { before_bytes: u64, after_bytes: u64 },
    /// Reset the target directory's Cargo artifacts because pruning `debug/deps` alone was not
    /// enough to get back within budget.
    ResetTargetDir { before_bytes: u64, after_bytes: u64 },
}

/// Apparent size in bytes of Cargo build artifacts directly inside `target_dir`, excluding SACE
/// slot workspace/staging/nested-slot directories and never following symlinks.
#[must_use]
pub fn target_artifact_bytes(target_dir: &Path) -> u64 {
    let Ok(entries) = fs::read_dir(target_dir) else {
        return 0;
    };
    entries
        .flatten()
        .filter(|entry| !warm_slot::is_preserved_slot_child(&entry.file_name().to_string_lossy()))
        .map(|entry| crate::scratch_gc::tree_size(&entry.path()))
        .fold(0_u64, u64::saturating_add)
}

/// Enforce `max_bytes` on a Cargo `target_dir` between runs (issue #301): if its Cargo artifacts
/// exceed `max_bytes`, first prune `debug/deps`, and if it is still over budget, clear the
/// remaining Cargo artifact entries in `target_dir` (never following symlinks and preserving any
/// sibling SACE slot workspace/staging directories).
/// True iff `target_dir` is a direct `slot-*` child of this process's own isolated target root
/// (`per_process_target_dir(repo_root, std::process::id())`), guaranteeing no other process or
/// user-configured external `CARGO_TARGET_DIR` can be pruned concurrently.
#[must_use]
pub(crate) fn is_owned_slot_target_dir(target_dir: &Path, repo_root: Option<&Path>) -> bool {
    let expected_parent = per_process_target_dir(repo_root, std::process::id());
    target_dir.parent() == Some(expected_parent.as_path())
        && target_dir
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with("slot-"))
}

pub fn prune_target_dir_if_over_budget(target_dir: &Path, max_bytes: u64) -> TargetPruneAction {
    if !fs::symlink_metadata(target_dir).is_ok_and(|m| m.is_dir()) {
        return TargetPruneAction::NotPresent;
    }
    let before_bytes = target_artifact_bytes(target_dir);
    if before_bytes <= max_bytes {
        return TargetPruneAction::UnderBudget {
            bytes: before_bytes,
        };
    }
    let deps = target_dir.join("debug").join("deps");
    if fs::symlink_metadata(&deps).is_ok_and(|m| m.is_dir()) {
        let _ = crate::scratch_gc::remove_dir_all_forced(&deps);
    }
    let after_deps = target_artifact_bytes(target_dir);
    if after_deps <= max_bytes {
        return TargetPruneAction::PrunedDeps {
            before_bytes,
            after_bytes: after_deps,
        };
    }
    if let Ok(entries) = fs::read_dir(target_dir) {
        for entry in entries.flatten() {
            if warm_slot::is_preserved_slot_child(&entry.file_name().to_string_lossy()) {
                continue;
            }
            let path = entry.path();
            if fs::symlink_metadata(&path).is_ok_and(|m| m.is_dir()) {
                let _ = crate::scratch_gc::remove_dir_all_forced(&path);
            } else {
                let _ = warm_slot::remove_entry(&path);
            }
        }
    }
    let after_bytes = target_artifact_bytes(target_dir);
    TargetPruneAction::ResetTargetDir {
        before_bytes,
        after_bytes,
    }
}

mod linked_packages;
