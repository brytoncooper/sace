//! 3-lane scheduler with weighted RAM admission control (`MemoryBudget`, issues #98 / #101): the
//! implementation of Model 27 (`models/server_scheduler_lanes.qnt`) and
//! `proofs/SACE/ServerSchedulerLanes.lean`.
//!
//! * [`JobLane::FastAst`]: in-process AST reads and `stage_batch` edits. Weight `0`, no slot, no
//!   precondition: it is never refused and never waits on the heavy lanes
//!   (`scheduler_fast_lane_nonblocking`, `invNoFastHolBlocking`).
//! * [`JobLane::Compile`]: `commit` / `preview_tx` (`validate_scoped`). Reserves
//!   [`COMPILE_WEIGHT_MB`] AND an exclusive worker slot `0..compile_slots`, atomically.
//! * [`JobLane::Test`]: `run_tests`. Reserves its [`TestClass`] weight (no slot).
//!
//! A heavy request the budget (or, for `Compile`, the slot table) cannot cover is refused AT ONCE
//! with [`AdmissionRejected`] (`OVERLOADED` / HTTP `429` + jittered `Retry-After`): nothing is
//! reserved or queued (`rejectOverBudget429`). Every admitted job holds a [`BudgetPermit`] whose
//! `Drop` is the ONE release path shared by finish, error, timeout, cancel and panic: it hands back
//! exactly the job's weight and slot (`release`, `scheduler_drain`).
//!
//! Beyond the model, the admission limit is the DYNAMIC `effective_budget_mb <= static_budget_mb`
//! set by [`crate::pressure::PressureController`], and under Yellow pressure `Test` keeps one
//! `Compile` weight in reserve. Both only strengthen the model's admission guard, so every model
//! invariant still holds with `MAX_MEM_BUDGET = static_budget_mb`. When the effective budget
//! shrinks below what running jobs already hold, `used_mb` may exceed it until they end; no NEW
//! heavy job is admitted until `used_mb + weight <= effective_budget_mb` again.

use crate::pressure::PressureLevel;
use crate::sgp_http::{rpc_code, rpc_error};
use sace_mcp::tool_registry::ToolLane;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

/// `Compile` (`commit` / `preview_tx`) reservation, MiB.
pub const COMPILE_WEIGHT_MB: u64 = 1536;

/// Cargo `run_tests` reservation, MiB.
pub const CARGO_TEST_WEIGHT_MB: u64 = 2048;

/// JVM / Quint / Lean (`lake`) `run_tests` reservation, MiB.
pub const JVM_TEST_WEIGHT_MB: u64 = 3072;

/// Any other (lightweight) `run_tests` reservation, MiB.
pub const LIGHT_TEST_WEIGHT_MB: u64 = 256;

/// Budget of [`LaneScheduler::unbounded`]: never binds, yet far below `u64::MAX` so sums never
/// saturate.
pub const UNBOUNDED_BUDGET_MB: u64 = 1 << 40;

/// `Compile` slots of [`LaneScheduler::unbounded`].
pub const UNBOUNDED_COMPILE_SLOTS: usize = 1024;

/// The three scheduler lanes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum JobLane {
    FastAst,
    Compile,
    Test,
}

impl JobLane {
    pub const ALL: [Self; 3] = [Self::FastAst, Self::Compile, Self::Test];

    /// Prometheus `lane` label.
    pub const fn name(self) -> &'static str {
        match self {
            Self::FastAst => "fast_ast",
            Self::Compile => "compile",
            Self::Test => "test",
        }
    }

    const fn index(self) -> usize {
        match self {
            Self::FastAst => 0,
            Self::Compile => 1,
            Self::Test => 2,
        }
    }
}

/// Memory class of a `run_tests` command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TestClass {
    /// `cargo ...` (and `cargo-*` subcommand binaries): [`CARGO_TEST_WEIGHT_MB`].
    Cargo,
    /// JVM build tools, Quint, Lean / `lake`: [`JVM_TEST_WEIGHT_MB`].
    Jvm,
    /// Everything else: [`LIGHT_TEST_WEIGHT_MB`].
    Light,
}

impl TestClass {
    pub const fn weight_mb(self) -> u64 {
        match self {
            Self::Cargo => CARGO_TEST_WEIGHT_MB,
            Self::Jvm => JVM_TEST_WEIGHT_MB,
            Self::Light => LIGHT_TEST_WEIGHT_MB,
        }
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::Cargo => "cargo",
            Self::Jvm => "jvm",
            Self::Light => "light",
        }
    }
}

/// Programs classified [`TestClass::Jvm`] (JVM build tools, Quint, Lean).
const JVM_PROGRAMS: [&str; 14] = [
    "java",
    "javac",
    "gradle",
    "gradlew",
    "mvn",
    "mvnw",
    "sbt",
    "kotlin",
    "kotlinc",
    "quint",
    "lake",
    "lean",
    "apalache-mc",
    "tlc",
];

/// Launchers whose first non-flag argument names the real program (`npx quint ...`).
const LAUNCHERS: [&str; 10] = [
    "npx", "bunx", "pnpm", "yarn", "env", "nice", "nohup", "time", "exec", "dlx",
];

/// Base name of a program path without a Windows executable suffix.
fn program_name(word: &str) -> &str {
    let base = word.rsplit(['/', '\\']).next().unwrap_or(word);
    base.strip_suffix(".exe")
        .or_else(|| base.strip_suffix(".bat"))
        .or_else(|| base.strip_suffix(".cmd"))
        .unwrap_or(base)
}

/// Classify a `run_tests` command by its program, looking through launchers
/// ([`LAUNCHERS`]): `cargo` / `cargo-*` -> Cargo, [`JVM_PROGRAMS`] -> Jvm, else Light.
pub fn classify_test_command(command: &str, args: &[String]) -> TestClass {
    let mut program: &str = program_name(command);
    let mut rest = args.iter();
    while LAUNCHERS.contains(&program) {
        match rest.find(|arg| !arg.starts_with('-') && !arg.contains('=')) {
            Some(next) => program = program_name(next),
            None => break,
        }
    }
    if program == "cargo" || program.starts_with("cargo-") {
        TestClass::Cargo
    } else if JVM_PROGRAMS.contains(&program) {
        TestClass::Jvm
    } else {
        TestClass::Light
    }
}

/// Why a heavy request was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RejectReason {
    /// `used_mb + weight` exceeds the effective budget.
    BudgetFull,
    /// `Compile`: every exclusive worker slot is busy.
    NoFreeSlot,
    /// `Test` under Yellow pressure: it fits the budget only by eating the `Compile` reserve.
    TestShedUnderPressure,
    /// Red pressure: the heavy admission budget is `0`.
    PressureRed,
}

impl RejectReason {
    pub const fn name(self) -> &'static str {
        match self {
            Self::BudgetFull => "budget_full",
            Self::NoFreeSlot => "no_free_compile_slot",
            Self::TestShedUnderPressure => "test_shed_under_pressure",
            Self::PressureRed => "pressure_red",
        }
    }

    /// `(base, span)`: `Retry-After` is drawn from `base..base + span` seconds.
    pub const fn retry_window_secs(self) -> (u64, u64) {
        match self {
            Self::PressureRed => (5, 6),
            Self::BudgetFull | Self::NoFreeSlot | Self::TestShedUnderPressure => (1, 4),
        }
    }
}

/// A heavy request refused at once (`OVERLOADED` / HTTP `429` + `Retry-After`); nothing was
/// reserved or queued.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdmissionRejected {
    pub lane: JobLane,
    /// Jittered, always `>= 1`.
    pub retry_after_secs: u64,
    /// MiB reserved when the request was refused.
    pub used_mb: u64,
    /// The admission limit the request was checked against (effective budget minus any reserve).
    pub limit_mb: u64,
    pub reason: RejectReason,
}

impl std::fmt::Display for AdmissionRejected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} lane over its memory budget ({}): {}/{} MiB reserved; retry after {}s",
            self.lane.name(),
            self.reason.name(),
            self.used_mb,
            self.limit_mb,
            self.retry_after_secs
        )
    }
}

impl std::error::Error for AdmissionRejected {}

impl AdmissionRejected {
    /// JSON-RPC `error.data` (its `retry_after_secs` becomes the HTTP `Retry-After` header).
    pub fn data(&self) -> Value {
        json!({
            "retry_after_secs": self.retry_after_secs,
            "lane": self.lane.name(),
            "reason": self.reason.name(),
            "used_mb": self.used_mb,
            "limit_mb": self.limit_mb,
            "http_status": 429,
        })
    }
}

/// `SplitMix64` finalizer: the deterministic `Retry-After` jitter source (no RNG dependency).
const fn splitmix64(seed: u64) -> u64 {
    let mut z = seed.wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

#[derive(Debug)]
struct LaneState {
    /// MiB reserved by active heavy jobs (`memUsed`).
    used_mb: u64,
    /// Current admission budget, `<= static_budget_mb`.
    effective_budget_mb: u64,
    level: PressureLevel,
    /// Free `Compile` worker slots (`slotHeld == FREE`).
    free_slots: BTreeSet<usize>,
    active_heavy: usize,
    fast_active: usize,
}

/// Process-wide 3-lane admission controller, shared (`Arc`) by every repo's MCP runtime.
#[derive(Debug)]
pub struct LaneScheduler {
    static_budget_mb: u64,
    compile_slots: usize,
    state: Mutex<LaneState>,
    admitted: [AtomicU64; 3],
    rejected: [AtomicU64; 3],
    retry_seq: AtomicU64,
    /// Raised whenever test capacity may have been freed: a heavy job's release, a pressure
    /// change, a repo's test slot coming back ([`crate::repo_backend::TestSlotPool`]) or a test
    /// job being queued. Queued `run_tests` dispatchers sleep on it instead of polling.
    capacity: Arc<CapacitySignal>,
}

/// Edge-triggered "capacity may have changed" broadcast (stdlib `Mutex` + `Condvar`, no
/// `unsafe`). A waiter reads [`Self::generation`] BEFORE probing for capacity and then
/// [`Self::wait_past`] that generation, so a release between the probe and the wait is never
/// lost.
#[derive(Debug, Default)]
pub struct CapacitySignal {
    generation: Mutex<u64>,
    changed: Condvar,
}

impl CapacitySignal {
    /// The current generation (bumped by every [`Self::notify`]).
    pub fn generation(&self) -> u64 {
        *self
            .generation
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Wake every waiter.
    pub fn notify(&self) {
        let mut generation = self
            .generation
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        *generation = generation.wrapping_add(1);
        self.changed.notify_all();
    }

    /// Block until the generation moves past `seen` or `timeout` elapses; returns the
    /// generation observed on wake-up.
    pub fn wait_past(&self, seen: u64, timeout: Duration) -> u64 {
        let generation = self
            .generation
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let (generation, _timed_out) = self
            .changed
            .wait_timeout_while(generation, timeout, |generation| *generation == seen)
            .unwrap_or_else(PoisonError::into_inner);
        *generation
    }
}

/// Point-in-time view of a [`LaneScheduler`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SchedulerSnapshot {
    pub used_mb: u64,
    pub static_budget_mb: u64,
    pub effective_budget_mb: u64,
    pub level: PressureLevel,
    pub active_heavy_jobs: usize,
    pub fast_active: usize,
    pub free_compile_slots: usize,
    pub compile_slots: usize,
}

impl SchedulerSnapshot {
    /// `invCleanIdle`: no heavy job, nothing reserved, every slot free.
    pub fn is_drained(&self) -> bool {
        self.active_heavy_jobs == 0
            && self.used_mb == 0
            && self.free_compile_slots == self.compile_slots
    }
}

impl LaneScheduler {
    /// A scheduler with a `static_budget_mb` `MemoryBudget` (at least `1`) and `compile_slots`
    /// exclusive `Compile` worker slots (at least `1`), Green with the full budget effective.
    pub fn new(static_budget_mb: u64, compile_slots: usize) -> Self {
        let static_budget_mb = static_budget_mb.max(1);
        let compile_slots = compile_slots.max(1);
        Self {
            static_budget_mb,
            compile_slots,
            state: Mutex::new(LaneState {
                used_mb: 0,
                effective_budget_mb: static_budget_mb,
                level: PressureLevel::Green,
                free_slots: (0..compile_slots).collect(),
                active_heavy: 0,
                fast_active: 0,
            }),
            admitted: Default::default(),
            rejected: Default::default(),
            retry_seq: AtomicU64::new(0),
            capacity: Arc::new(CapacitySignal::default()),
        }
    }

    /// The signal raised whenever test capacity may have been freed (see the field docs).
    pub fn capacity_signal(&self) -> &Arc<CapacitySignal> {
        &self.capacity
    }

    /// A scheduler that never binds ([`UNBOUNDED_BUDGET_MB`], [`UNBOUNDED_COMPILE_SLOTS`]): the
    /// registry default, so embedders and tests keep their unthrottled behaviour; `serve`
    /// installs a real one.
    pub fn unbounded() -> Self {
        Self::new(UNBOUNDED_BUDGET_MB, UNBOUNDED_COMPILE_SLOTS)
    }

    /// Seed the `Retry-After` jitter sequence (DST reproducibility).
    pub fn with_retry_seed(self, seed: u64) -> Self {
        self.retry_seq.store(seed, Ordering::Relaxed);
        self
    }

    pub fn static_budget_mb(&self) -> u64 {
        self.static_budget_mb
    }

    pub fn compile_slots(&self) -> usize {
        self.compile_slots
    }

    fn state(&self) -> MutexGuard<'_, LaneState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Publish the pressure controller's decision: the level and the effective budget (clamped
    /// to the static budget). Running jobs are never revoked.
    pub fn set_pressure(&self, level: PressureLevel, effective_budget_mb: u64) {
        let mut state = self.state();
        state.level = level;
        state.effective_budget_mb = effective_budget_mb.min(self.static_budget_mb);
        drop(state);
        self.capacity.notify();
    }

    /// `FastAst`: always admitted at once, weight `0`, no slot (`admitFast` has no precondition).
    pub fn admit_fast(self: &Arc<Self>) -> BudgetPermit {
        let mut state = self.state();
        state.fast_active = state.fast_active.saturating_add(1);
        drop(state);
        self.admitted[JobLane::FastAst.index()].fetch_add(1, Ordering::Relaxed);
        BudgetPermit {
            scheduler: Arc::clone(self),
            lane: JobLane::FastAst,
            weight_mb: 0,
            slot: None,
        }
    }

    /// `Compile`: [`COMPILE_WEIGHT_MB`] and a free exclusive slot, atomically, or `429` at once.
    pub fn try_admit_compile(self: &Arc<Self>) -> Result<BudgetPermit, AdmissionRejected> {
        self.try_admit_heavy(JobLane::Compile, COMPILE_WEIGHT_MB, true)
    }

    /// `Test`: the class weight within the budget, or `429` at once.
    pub fn try_admit_test(
        self: &Arc<Self>,
        class: TestClass,
    ) -> Result<BudgetPermit, AdmissionRejected> {
        self.try_admit_heavy(JobLane::Test, class.weight_mb(), true)
    }

    /// Admit `lane` with an explicit weight (`FastAst` ignores it and is never refused).
    pub fn try_admit(
        self: &Arc<Self>,
        lane: JobLane,
        weight_mb: u64,
    ) -> Result<BudgetPermit, AdmissionRejected> {
        match lane {
            JobLane::FastAst => Ok(self.admit_fast()),
            JobLane::Compile | JobLane::Test => self.try_admit_heavy(lane, weight_mb, true),
        }
    }

    /// The heavy-lane admission guard (`compileAdmissible` / `testAdmissible`, strengthened by the
    /// dynamic budget). The weight is clamped to `1..=static_budget_mb` so one job alone can
    /// always run on an idle Green server. Refusal reserves nothing.
    fn try_admit_heavy(
        self: &Arc<Self>,
        lane: JobLane,
        requested_mb: u64,
        record_refusal: bool,
    ) -> Result<BudgetPermit, AdmissionRejected> {
        let weight_mb = requested_mb.clamp(1, self.static_budget_mb);
        let mut state = self.state();
        let reserve_mb = if lane == JobLane::Test && state.level == PressureLevel::Yellow {
            COMPILE_WEIGHT_MB.min(state.effective_budget_mb)
        } else {
            0
        };
        let limit_mb = state.effective_budget_mb.saturating_sub(reserve_mb);
        let wanted_mb = state.used_mb.saturating_add(weight_mb);
        let reason = if state.level == PressureLevel::Red || state.effective_budget_mb == 0 {
            Some(RejectReason::PressureRed)
        } else if wanted_mb > limit_mb {
            if reserve_mb > 0 && wanted_mb <= state.effective_budget_mb {
                Some(RejectReason::TestShedUnderPressure)
            } else {
                Some(RejectReason::BudgetFull)
            }
        } else if lane == JobLane::Compile && state.free_slots.is_empty() {
            Some(RejectReason::NoFreeSlot)
        } else {
            None
        };
        if let Some(reason) = reason {
            let used_mb = state.used_mb;
            drop(state);
            if record_refusal {
                self.rejected[lane.index()].fetch_add(1, Ordering::Relaxed);
            }
            return Err(AdmissionRejected {
                lane,
                retry_after_secs: if record_refusal {
                    self.retry_after_secs(reason)
                } else {
                    1
                },
                used_mb,
                limit_mb,
                reason,
            });
        }
        let slot = if lane == JobLane::Compile {
            state.free_slots.pop_first()
        } else {
            None
        };
        state.used_mb = wanted_mb;
        state.active_heavy = state.active_heavy.saturating_add(1);
        drop(state);
        self.admitted[lane.index()].fetch_add(1, Ordering::Relaxed);
        Ok(BudgetPermit {
            scheduler: Arc::clone(self),
            lane,
            weight_mb,
            slot,
        })
    }

    /// Jittered `Retry-After` within the reason's window (always `>= 1`).
    fn retry_after_secs(&self, reason: RejectReason) -> u64 {
        let (base, span) = reason.retry_window_secs();
        let draw = splitmix64(self.retry_seq.fetch_add(1, Ordering::Relaxed));
        base.max(1) + draw % span.max(1)
    }

    /// The ONE release path (`release`): exactly the job's weight and slot come back.
    fn release(&self, lane: JobLane, weight_mb: u64, slot: Option<usize>) {
        let mut state = self.state();
        if lane == JobLane::FastAst {
            state.fast_active = state.fast_active.saturating_sub(1);
            return;
        }
        state.used_mb = state.used_mb.saturating_sub(weight_mb);
        state.active_heavy = state.active_heavy.saturating_sub(1);
        if let Some(slot) = slot {
            state.free_slots.insert(slot);
        }
        drop(state);
        self.capacity.notify();
    }

    pub fn snapshot(&self) -> SchedulerSnapshot {
        let state = self.state();
        SchedulerSnapshot {
            used_mb: state.used_mb,
            static_budget_mb: self.static_budget_mb,
            effective_budget_mb: state.effective_budget_mb,
            level: state.level,
            active_heavy_jobs: state.active_heavy,
            fast_active: state.fast_active,
            free_compile_slots: state.free_slots.len(),
            compile_slots: self.compile_slots,
        }
    }

    pub fn admitted_total(&self, lane: JobLane) -> u64 {
        self.admitted[lane.index()].load(Ordering::Relaxed)
    }

    pub fn rejected_total(&self, lane: JobLane) -> u64 {
        self.rejected[lane.index()].load(Ordering::Relaxed)
    }

    /// Append the `MemoryBudget` gauges and the per-lane `429` counter in Prometheus text format.
    pub fn render_prometheus(&self, out: &mut String) {
        let snap = self.snapshot();
        let gauges = [
            (
                "sace_memory_budget_used_mb",
                "MiB reserved by admitted Compile / Test jobs.",
                snap.used_mb,
            ),
            (
                "sace_memory_budget_limit_mb",
                "Static MemoryBudget (--memory-budget-mb or auto-detected), MiB.",
                snap.static_budget_mb,
            ),
            (
                "sace_memory_budget_effective_mb",
                "Heavy-lane admission budget after the pressure auto-throttle, MiB.",
                snap.effective_budget_mb,
            ),
            (
                "sace_pressure_level",
                "OS pressure level (0 green, 1 yellow, 2 red).",
                snap.level.gauge(),
            ),
        ];
        for (name, help, value) in gauges {
            let _ = writeln!(out, "# HELP {name} {help}");
            let _ = writeln!(out, "# TYPE {name} gauge");
            let _ = writeln!(out, "{name} {value}");
        }
        let _ = writeln!(
            out,
            "# HELP sace_admission_rejected_total Requests refused with 429 by the lane scheduler."
        );
        let _ = writeln!(out, "# TYPE sace_admission_rejected_total counter");
        for lane in JobLane::ALL {
            let _ = writeln!(
                out,
                "sace_admission_rejected_total{{lane=\"{}\"}} {}",
                lane.name(),
                self.rejected_total(lane)
            );
        }
    }
}

/// RAII reservation of one admitted job. Dropping it, on finish, error, timeout, cancel or an
/// unwinding panic alike, returns exactly its weight and its `Compile` slot.
#[derive(Debug)]
#[must_use = "dropping the permit releases its reservation at once"]
pub struct BudgetPermit {
    scheduler: Arc<LaneScheduler>,
    lane: JobLane,
    weight_mb: u64,
    slot: Option<usize>,
}

impl BudgetPermit {
    pub fn lane(&self) -> JobLane {
        self.lane
    }

    pub fn weight_mb(&self) -> u64 {
        self.weight_mb
    }

    /// The exclusive worker slot (`Compile` only).
    pub fn slot(&self) -> Option<usize> {
        self.slot
    }
}

impl Drop for BudgetPermit {
    fn drop(&mut self) {
        self.scheduler.release(self.lane, self.weight_mb, self.slot);
    }
}

/// Child environment caps every `run_tests` command gets unless the run or the server's own
/// environment already sets the key: a 2 GiB JVM heap (Gradle / Maven / Quint / Lean tooling
/// otherwise size the heap from host RAM). `CARGO_BUILD_JOBS` is already bounded by
/// `sace_mcp::test_runner`.
pub const DEFAULT_CHILD_ENV: [(&str, &str); 1] = [("_JAVA_OPTIONS", "-Xmx2G")];

/// The [`DEFAULT_CHILD_ENV`] entries `is_set` (the server's environment) does not override.
pub fn default_child_env(is_set: impl Fn(&str) -> bool) -> Vec<(&'static str, &'static str)> {
    DEFAULT_CHILD_ENV
        .iter()
        .filter(|(key, _)| !is_set(key))
        .copied()
        .collect()
}

/// Opt-in switch (`1`) read by [`cgroup_scope_enabled`] for wrapping a job in a cgroup v2 scope
/// ([`systemd_scope_argv`]). Helper only: the `run_tests` path does not wrap commands yet.
pub const CGROUP_SCOPE_ENV: &str = "SACE_RUN_TESTS_CGROUP_SCOPE";

/// cgroup v2 limits of one sandboxed job (`systemd-run --scope` properties).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScopeLimits {
    /// `MemoryHigh` (reclaim pressure starts), MiB.
    pub memory_high_mb: u64,
    /// `MemoryMax` (OOM-kill inside the scope only), MiB.
    pub memory_max_mb: u64,
    /// `CPUQuota`, percent of one CPU (`200` = two cores).
    pub cpu_quota_pct: u32,
}

impl ScopeLimits {
    /// Limits for a job reserving `weight_mb`: `MemoryHigh` at the weight, `MemoryMax` 25% above.
    pub fn for_weight(weight_mb: u64, cpu_quota_pct: u32) -> Self {
        let weight_mb = weight_mb.max(1);
        Self {
            memory_high_mb: weight_mb,
            memory_max_mb: weight_mb.saturating_add(weight_mb / 4),
            cpu_quota_pct: cpu_quota_pct.max(1),
        }
    }
}

/// `systemd-run --user --scope` argv running `command args...` under `limits`, so a runaway
/// job is reclaimed / OOM-killed inside its own cgroup instead of taking the host down.
pub fn systemd_scope_argv(limits: ScopeLimits, command: &str, args: &[String]) -> Vec<String> {
    let mut wrapped = vec![
        "systemd-run".to_string(),
        "--user".to_string(),
        "--scope".to_string(),
        "--quiet".to_string(),
        "-p".to_string(),
        format!("MemoryHigh={}M", limits.memory_high_mb),
        "-p".to_string(),
        format!("MemoryMax={}M", limits.memory_max_mb),
        "-p".to_string(),
        format!("CPUQuota={}%", limits.cpu_quota_pct),
        "--".to_string(),
        command.to_string(),
    ];
    wrapped.extend(args.iter().cloned());
    wrapped
}

/// Whether a cgroup scope should wrap `run_tests`: [`CGROUP_SCOPE_ENV`] is `1` (`switch`), the
/// host is Linux and `systemd-run` is on `PATH` (`path_var`). Best effort: off by default.
pub fn cgroup_scope_enabled(switch: Option<&str>, path_var: Option<&std::ffi::OsStr>) -> bool {
    if switch.map(str::trim) != Some("1") || !cfg!(target_os = "linux") {
        return false;
    }
    path_var.is_some_and(|paths| {
        std::env::split_paths(paths).any(|dir| dir.join("systemd-run").is_file())
    })
}

/// The lane of one MCP `tools/call` (Model 27), from the single tool registry
/// ([`sace_mcp::tool_registry`], issue #215): `run_tests` / `run_codegen` are `Test`, `commit` /
/// `preview_tx` on a tx are `Compile` (`validate_scoped`), everything else (reads, `stage_batch`
/// and the other edits, `begin_tx`, `abort`) is `FastAst`.
pub fn tool_lane(tool: &str, has_tx: bool) -> JobLane {
    match sace_mcp::tool_registry::ToolDescriptor::of(tool).scheduler_lane {
        ToolLane::Test => JobLane::Test,
        ToolLane::CompileOnTx if has_tx => JobLane::Compile,
        ToolLane::CompileOnTx | ToolLane::FastAst => JobLane::FastAst,
    }
}

/// Memory class of `run_tests` arguments (`command` + `args`): Cargo exactly when the caller's
/// Cargo detection says so (`is_cargo`, the same test that hands out a Cargo slot), else by
/// program ([`classify_test_command`]).
pub fn run_tests_class(args: &Value, is_cargo: bool) -> TestClass {
    if let Some(commands) = args.get("commands").and_then(Value::as_array) {
        let floor = if is_cargo {
            TestClass::Cargo
        } else {
            TestClass::Light
        };
        return commands
            .iter()
            .filter_map(Value::as_array)
            .filter_map(|words| words.split_first())
            .filter_map(|(program, words)| {
                let program = program.as_str()?;
                let words = words
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect::<Vec<_>>();
                Some(classify_test_command(program, &words))
            })
            .chain(std::iter::once(floor))
            .max_by_key(|class| class.weight_mb())
            .unwrap_or(floor);
    }
    if is_cargo {
        return TestClass::Cargo;
    }
    let command = args
        .get("command")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let command_args: Vec<String> = args
        .get("args")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    classify_test_command(command, &command_args)
}

impl LaneScheduler {
    /// Admit one call on `lane` (`class` weighs a `Test`); `FastAst` is never refused.
    pub fn admit_lane(
        self: &Arc<Self>,
        lane: JobLane,
        class: TestClass,
    ) -> Result<BudgetPermit, AdmissionRejected> {
        match lane {
            JobLane::FastAst => Ok(self.admit_fast()),
            JobLane::Compile => self.try_admit_compile(),
            JobLane::Test => self.try_admit_test(class),
        }
    }
}

/// The MCP refusal of an [`AdmissionRejected`] call: JSON-RPC `OVERLOADED`, whose
/// `error.data.retry_after_secs` the HTTP layer turns into `429` + `Retry-After`. A refused
/// tx stays open (`tx_alive`).
pub(crate) fn admission_rejected_reply(
    id: Value,
    tx_id: Option<u64>,
    refused: &AdmissionRejected,
) -> Value {
    let mut err = rpc_error(id, rpc_code::OVERLOADED, refused.to_string());
    let mut data = refused.data();
    if let (Some(tx_id), Some(fields)) = (tx_id, data.as_object_mut()) {
        fields.insert("tx_id".into(), json!(tx_id));
        fields.insert("tx_alive".into(), json!(true));
    }
    if let Some(obj) = err.get_mut("error").and_then(Value::as_object_mut) {
        obj.insert("data".into(), data);
    }
    err
}

impl crate::repo_backend::McpRuntime {
    /// Share the process-wide lane scheduler (`RegistryConfig::scheduler`). Call it before the
    /// runtime serves any call.
    pub fn with_scheduler(mut self, scheduler: Arc<LaneScheduler>) -> Self {
        self.attach_capacity_signal(scheduler.capacity_signal());
        self.scheduler = scheduler;
        self
    }

    /// The lane scheduler every heavy tool call of this repo is admitted through.
    pub fn scheduler(&self) -> &Arc<LaneScheduler> {
        &self.scheduler
    }
}

#[cfg(test)]
mod admission_tests {
    use super::{
        COMPILE_WEIGHT_MB, JobLane, LaneScheduler, RejectReason, TestClass,
        admission_rejected_reply, run_tests_class, tool_lane,
    };
    use crate::sgp_http::rpc_code;
    use serde_json::json;
    use std::sync::Arc;

    #[test]
    fn scheduler_tool_lanes_follow_model_27() {
        assert_eq!(tool_lane("run_tests", false), JobLane::Test);
        assert_eq!(tool_lane("run_tests", true), JobLane::Test);
        assert_eq!(tool_lane("commit", true), JobLane::Compile);
        assert_eq!(tool_lane("preview_tx", true), JobLane::Compile);
        // #215: generators are heavy external processes, admitted like tests.
        assert_eq!(tool_lane("run_codegen", true), JobLane::Test);
        assert_eq!(tool_lane("no_such_tool", true), JobLane::FastAst);
        for fast in [
            "read_symbol",
            "stage_batch",
            "write_symbol",
            "begin_tx",
            "abort",
        ] {
            assert_eq!(tool_lane(fast, true), JobLane::FastAst, "{fast}");
        }
        assert_eq!(
            tool_lane("commit", false),
            JobLane::FastAst,
            "no tx: the engine refuses it"
        );
    }

    #[test]
    fn scheduler_run_tests_class_from_mcp_arguments() {
        let quint = json!({ "command": "npx", "args": ["quint", "test", "m.qnt"] });
        assert_eq!(run_tests_class(&quint, false), TestClass::Jvm);
        let cargo = json!({ "command": "sh", "args": ["-c", "cargo test"] });
        assert_eq!(
            run_tests_class(&cargo, true),
            TestClass::Cargo,
            "the slot detector wins"
        );
        assert_eq!(
            run_tests_class(&json!({ "command": "pytest" }), false),
            TestClass::Light
        );
        assert_eq!(run_tests_class(&json!({}), false), TestClass::Light);
    }

    /// `admit_lane` + the `OVERLOADED` reply: `FastAst` at saturation, a 429 carrying
    /// `retry_after_secs` (the HTTP `Retry-After`), the tx kept alive, nothing reserved.
    #[test]
    fn scheduler_admit_lane_and_overloaded_reply() {
        let s = Arc::new(LaneScheduler::new(COMPILE_WEIGHT_MB, 1));
        let compile = s.admit_lane(JobLane::Compile, TestClass::Light).unwrap();
        let fast = s.admit_lane(JobLane::FastAst, TestClass::Jvm).unwrap();
        assert_eq!(fast.weight_mb(), 0);
        let refused = s.admit_lane(JobLane::Test, TestClass::Cargo).unwrap_err();
        assert_eq!(refused.reason, RejectReason::BudgetFull);
        let reply = admission_rejected_reply(json!(7), Some(42), &refused);
        assert_eq!(reply["id"], 7);
        assert_eq!(reply["error"]["code"], rpc_code::OVERLOADED);
        let data = &reply["error"]["data"];
        assert_eq!(data["retry_after_secs"], refused.retry_after_secs);
        assert_eq!(data["lane"], "test");
        assert_eq!(data["tx_id"], 42);
        assert_eq!(data["tx_alive"], true);
        assert_eq!(data["http_status"], 429);
        let no_tx = admission_rejected_reply(json!(8), None, &refused);
        assert!(no_tx["error"]["data"].get("tx_id").is_none());
        assert_eq!(s.snapshot().used_mb, COMPILE_WEIGHT_MB);
        drop((compile, fast));
        assert!(s.snapshot().is_drained());
    }
}

#[cfg(test)]
mod tests {
    use super::{
        AdmissionRejected, CGROUP_SCOPE_ENV, COMPILE_WEIGHT_MB, CapacitySignal, JobLane,
        LaneScheduler, RejectReason, ScopeLimits, TestClass, cgroup_scope_enabled,
        classify_test_command, default_child_env, systemd_scope_argv,
    };
    use crate::pressure::PressureLevel;
    use std::ffi::OsStr;
    use std::sync::Arc;
    use std::time::Duration;

    fn strings(words: &[&str]) -> Vec<String> {
        words.iter().map(|word| (*word).to_string()).collect()
    }

    #[test]
    fn capacity_signal_wakes_waiters_and_never_loses_a_release() {
        let signal = Arc::new(CapacitySignal::default());
        // A release between the probe and the wait is not lost: the wait returns at once.
        let seen = signal.generation();
        signal.notify();
        assert_ne!(signal.wait_past(seen, Duration::from_mins(1)), seen);
        // A sleeping waiter wakes on the next release (bounded only by a generous timeout).
        let seen = signal.generation();
        let waiter = {
            let signal = Arc::clone(&signal);
            std::thread::spawn(move || signal.wait_past(seen, Duration::from_mins(1)))
        };
        signal.notify();
        assert_ne!(waiter.join().expect("waiter"), seen);
        // Releasing a permit and changing pressure both raise the scheduler's signal.
        let lanes = Arc::new(LaneScheduler::new(COMPILE_WEIGHT_MB, 1));
        let seen = lanes.capacity_signal().generation();
        let permit = lanes.try_admit_compile().expect("admit");
        assert_eq!(
            lanes.capacity_signal().generation(),
            seen,
            "admission is silent"
        );
        drop(permit);
        let released = lanes.capacity_signal().generation();
        assert_ne!(released, seen);
        lanes.set_pressure(PressureLevel::Green, COMPILE_WEIGHT_MB);
        assert_ne!(lanes.capacity_signal().generation(), released);
    }

    /// `invNoFastHolBlocking` / `scheduler_fast_lane_nonblocking_saturated`: budget exactly full
    /// and every slot busy, yet `FastAst` is admitted at once and changes nothing heavy.
    #[test]
    fn scheduler_fast_lane_admitted_at_full_saturation() {
        let s = Arc::new(LaneScheduler::new(2 * COMPILE_WEIGHT_MB + 1024, 2));
        let c1 = s.try_admit_compile().unwrap();
        let c2 = s.try_admit_compile().unwrap();
        let tests: Vec<_> = (0..4)
            .map(|_| s.try_admit_test(TestClass::Light).unwrap())
            .collect();
        let full = s.snapshot();
        assert_eq!(full.used_mb, full.static_budget_mb);
        assert_eq!(full.free_compile_slots, 0);

        let refused = s.try_admit_test(TestClass::Light).unwrap_err();
        assert_eq!(refused.reason, RejectReason::BudgetFull);
        assert!((1..=4).contains(&refused.retry_after_secs));
        assert_eq!(s.snapshot(), full, "a 429 reserves nothing");

        let fast = s.admit_fast();
        assert_eq!(fast.lane(), JobLane::FastAst);
        assert_eq!(fast.weight_mb(), 0);
        let with_fast = s.snapshot();
        assert_eq!(with_fast.used_mb, full.used_mb);
        assert_eq!(with_fast.fast_active, 1);
        assert_eq!(s.rejected_total(JobLane::FastAst), 0);

        drop((c1, c2, tests, fast));
        assert!(s.snapshot().is_drained());
        assert_eq!(s.snapshot().fast_active, 0);
    }

    /// `invSlotExclusive`: distinct active `Compile` jobs hold distinct slots; with every slot busy
    /// a `Compile` is refused at once even when the budget has room; a freed slot is reused.
    #[test]
    fn scheduler_compile_slots_exclusive_and_reused() {
        let s = Arc::new(LaneScheduler::new(100_000, 2));
        let c1 = s.try_admit_compile().unwrap();
        let c2 = s.try_admit_compile().unwrap();
        assert_eq!((c1.slot(), c2.slot()), (Some(0), Some(1)));
        let busy = s.try_admit_compile().unwrap_err();
        assert_eq!(busy.reason, RejectReason::NoFreeSlot);
        assert_eq!(busy.used_mb, 2 * COMPILE_WEIGHT_MB);
        assert_eq!(s.snapshot().used_mb, 2 * COMPILE_WEIGHT_MB);
        let test = s.try_admit_test(TestClass::Cargo).unwrap();
        assert_eq!(test.slot(), None, "Test never takes a worker slot");
        drop(c1);
        let c3 = s.try_admit_compile().unwrap();
        assert_eq!(c3.slot(), Some(0));
        drop((c2, c3, test));
        assert!(s.snapshot().is_drained());
    }

    /// The single RAII release path: finish, error, timeout, cancel and an unwinding panic all
    /// hand back exactly the weight and slot (`scheduler_drain`).
    #[test]
    fn scheduler_permit_released_on_every_exit() {
        let s = Arc::new(LaneScheduler::new(10_000, 2));
        {
            let _finish = s.try_admit_test(TestClass::Cargo).unwrap();
        }
        let run = |fail: bool| -> Result<u64, String> {
            let permit = s.try_admit_compile().map_err(|e| e.to_string())?;
            if fail {
                return Err("validator error".to_string());
            }
            Ok(permit.weight_mb())
        };
        assert!(run(true).is_err());
        assert_eq!(run(false), Ok(COMPILE_WEIGHT_MB));
        let worker = Arc::clone(&s);
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _held = worker.try_admit_compile().unwrap();
            std::panic::resume_unwind(Box::new("worker panicked"));
        }));
        assert!(panicked.is_err());
        let cancelled = s.try_admit_test(TestClass::Jvm).unwrap();
        drop(cancelled);
        let snap = s.snapshot();
        assert!(snap.is_drained(), "{snap:?}");
        assert_eq!(s.admitted_total(JobLane::Compile), 3);
    }

    /// Yellow keeps one `Compile` weight in reserve (tests are shed first), Red refuses every
    /// heavy request with a longer `Retry-After`, and `FastAst` stays open throughout.
    #[test]
    fn scheduler_yellow_sheds_tests_and_red_closes_heavy_lanes() {
        let s = Arc::new(LaneScheduler::new(8192, 2));
        s.set_pressure(PressureLevel::Yellow, 3072);
        let shed = s.try_admit_test(TestClass::Cargo).unwrap_err();
        assert_eq!(shed.reason, RejectReason::TestShedUnderPressure);
        assert_eq!(shed.limit_mb, 3072 - COMPILE_WEIGHT_MB);
        let light = s.try_admit_test(TestClass::Light).unwrap();
        let compile = s.try_admit_compile().unwrap();

        s.set_pressure(PressureLevel::Red, 0);
        let red = s.try_admit_compile().unwrap_err();
        assert_eq!(red.reason, RejectReason::PressureRed);
        assert!((5..=10).contains(&red.retry_after_secs));
        assert_eq!(
            s.try_admit_test(TestClass::Light).unwrap_err().reason,
            RejectReason::PressureRed
        );
        let fast = s.admit_fast();
        assert_eq!(s.rejected_total(JobLane::FastAst), 0);
        assert_eq!(s.rejected_total(JobLane::Compile), 1);
        assert_eq!(s.rejected_total(JobLane::Test), 2);

        drop((light, compile, fast));
        s.set_pressure(PressureLevel::Green, 2 * 8192);
        let snap = s.snapshot();
        assert_eq!(
            snap.effective_budget_mb, 8192,
            "clamped to the static budget"
        );
        assert!(snap.is_drained());
    }

    #[test]
    fn scheduler_weight_clamps_to_static_budget() {
        let s = Arc::new(LaneScheduler::new(1024, 1));
        let jvm = s.try_admit_test(TestClass::Jvm).unwrap();
        assert_eq!(jvm.weight_mb(), 1024);
        assert_eq!(
            s.try_admit_test(TestClass::Light).unwrap_err().reason,
            RejectReason::BudgetFull
        );
        drop(jvm);
        assert_eq!(
            s.try_admit(JobLane::FastAst, 99_999).unwrap().weight_mb(),
            0
        );
        assert_eq!(s.try_admit(JobLane::Test, 0).unwrap().weight_mb(), 1);
        assert!(LaneScheduler::unbounded().static_budget_mb() > 1 << 30);
    }

    #[test]
    fn scheduler_retry_after_is_seeded_jitter() {
        let a = Arc::new(LaneScheduler::new(1, 1).with_retry_seed(7));
        let b = Arc::new(LaneScheduler::new(1, 1).with_retry_seed(7));
        let _hold_a = a.try_admit_test(TestClass::Light).unwrap();
        let _hold_b = b.try_admit_test(TestClass::Light).unwrap();
        let draws = |s: &Arc<LaneScheduler>| -> Vec<u64> {
            (0..32)
                .map(|_| s.try_admit_compile().unwrap_err().retry_after_secs)
                .collect()
        };
        let ra = draws(&a);
        assert_eq!(ra, draws(&b));
        assert!(ra.iter().all(|secs| (1..=4).contains(secs)));
        assert!(ra.iter().any(|secs| *secs != ra[0]), "jittered: {ra:?}");
    }

    #[test]
    fn scheduler_rejection_data_and_prometheus() {
        let s = Arc::new(LaneScheduler::new(1000, 1));
        let _hold = s.try_admit_compile().unwrap();
        let err: AdmissionRejected = s.try_admit_test(TestClass::Light).unwrap_err();
        let data = err.data();
        assert_eq!(data["http_status"], 429);
        assert_eq!(data["lane"], "test");
        assert_eq!(data["reason"], "budget_full");
        assert!(data["retry_after_secs"].as_u64().unwrap() >= 1);
        assert!(err.to_string().contains("test lane"));
        let mut out = String::new();
        s.render_prometheus(&mut out);
        for needle in [
            "sace_memory_budget_used_mb 1000",
            "sace_memory_budget_limit_mb 1000",
            "sace_memory_budget_effective_mb 1000",
            "sace_pressure_level 0",
            "sace_admission_rejected_total{lane=\"test\"} 1",
            "sace_admission_rejected_total{lane=\"compile\"} 0",
            "sace_admission_rejected_total{lane=\"fast_ast\"} 0",
        ] {
            assert!(out.contains(needle), "{needle} missing from:\n{out}");
        }
    }

    #[test]
    fn scheduler_classifies_test_commands() {
        let none: Vec<String> = Vec::new();
        assert_eq!(
            classify_test_command("cargo", &strings(&["test"])),
            TestClass::Cargo
        );
        assert_eq!(
            classify_test_command("/usr/bin/cargo", &none),
            TestClass::Cargo
        );
        assert_eq!(
            classify_test_command("cargo-nextest", &none),
            TestClass::Cargo
        );
        assert_eq!(
            classify_test_command("env", &strings(&["RUST_LOG=1", "cargo", "test"])),
            TestClass::Cargo
        );
        assert_eq!(
            classify_test_command("npx", &strings(&["--yes", "quint", "test"])),
            TestClass::Jvm
        );
        assert_eq!(classify_test_command("./gradlew", &none), TestClass::Jvm);
        assert_eq!(
            classify_test_command("lake", &strings(&["build"])),
            TestClass::Jvm
        );
        assert_eq!(
            classify_test_command("C:\\jdk\\bin\\java.exe", &none),
            TestClass::Jvm
        );
        assert_eq!(classify_test_command("python3", &none), TestClass::Light);
        assert_eq!(classify_test_command("npx", &none), TestClass::Light);
        assert_eq!(TestClass::Cargo.weight_mb(), 2048);
        assert_eq!(TestClass::Jvm.weight_mb(), 3072);
        assert_eq!(TestClass::Light.weight_mb(), 256);
        let batch = serde_json::json!({"commands": [["cargo", "test"], ["gradle", "test"]]});
        assert_eq!(super::run_tests_class(&batch, true), TestClass::Jvm);
    }

    #[test]
    fn scheduler_sandbox_env_caps_and_systemd_scope() {
        assert_eq!(
            default_child_env(|_| false),
            vec![("_JAVA_OPTIONS", "-Xmx2G")]
        );
        assert!(default_child_env(|key| key == "_JAVA_OPTIONS").is_empty());
        let limits = ScopeLimits::for_weight(2048, 200);
        assert_eq!(limits.memory_max_mb, 2560);
        let argv = systemd_scope_argv(limits, "cargo", &strings(&["test", "-p", "x"]));
        assert_eq!(
            argv,
            strings(&[
                "systemd-run",
                "--user",
                "--scope",
                "--quiet",
                "-p",
                "MemoryHigh=2048M",
                "-p",
                "MemoryMax=2560M",
                "-p",
                "CPUQuota=200%",
                "--",
                "cargo",
                "test",
                "-p",
                "x",
            ])
        );
        assert!(!cgroup_scope_enabled(None, Some(OsStr::new("/usr/bin"))));
        assert!(!cgroup_scope_enabled(
            Some("0"),
            Some(OsStr::new("/usr/bin"))
        ));
        assert!(!cgroup_scope_enabled(Some("1"), None));
        assert_eq!(CGROUP_SCOPE_ENV, "SACE_RUN_TESTS_CGROUP_SCOPE");
    }
}

/// A queued test's internal probe preserves the same memory limits without counting a refusal.
pub(crate) fn try_admit_queued_test(
    scheduler: &Arc<LaneScheduler>,
    class: TestClass,
) -> Option<BudgetPermit> {
    scheduler
        .try_admit_heavy(JobLane::Test, class.weight_mb(), false)
        .ok()
}
