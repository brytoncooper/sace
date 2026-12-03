//! Closed-loop OS memory pressure for the heavy-lane `MemoryBudget` (issue #101).
//!
//! Pure stdlib parsers for Linux `/proc/meminfo`, cgroup v2 `memory.max` / `memory.current` and
//! PSI `/proc/pressure/{memory,cpu}` (`some avg10`), a [`PressureSampler`] seam
//! ([`SystemPressureSampler`] in production, [`FakePressureSampler`] for the DST), and the AIMD
//! [`PressureController`] that drives the dynamic `effective_budget_mb` of
//! [`LaneScheduler`]:
//!
//! * Green (`MemAvailable >= 30%`, low PSI): additive increase toward `static_budget_mb`;
//! * Yellow (`15..30%`, or moderate memory / CPU PSI): multiplicative decrease, floored at a
//!   quarter of the static budget, and `Test` admission keeps one `Compile` weight in reserve
//!   (tests are shed first, `FastAst` stays open);
//! * Red (`< 15%`, or high memory PSI): heavy admission budget `0` (every `Compile` / `Test`
//!   request gets `429 + Retry-After`), `FastAst` stays open.
//!
//! Hosts without these files (macOS, Windows) sample nothing and the budget stays static. All
//! arithmetic is integer: PSI percentages are hundredths (`12.34%` -> `1234`).

use crate::scheduler::LaneScheduler;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

/// Background sampling period of `serve`'s pressure loop.
pub const SAMPLE_INTERVAL_MS: u64 = 500;

/// One MiB in bytes.
const MIB: u64 = 1024 * 1024;

/// Highest PSI value in hundredths of a percent (`100.00%`).
pub const MAX_PSI_HUNDREDTHS: u32 = 10_000;

/// Static budget when neither the host RAM nor a cgroup limit can be read.
pub const FALLBACK_STATIC_BUDGET_MB: u64 = 4096;

/// Host memory read from `/proc/meminfo`, in MiB.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MemInfo {
    pub total_mb: u64,
    pub available_mb: u64,
}

/// Parse `MemTotal` and `MemAvailable` (kB) out of `/proc/meminfo` text. `None` when either is
/// missing or `MemTotal` is `0`; `MemAvailable` is clamped to `MemTotal`.
pub fn parse_meminfo(text: &str) -> Option<MemInfo> {
    let mut total_kb = None;
    let mut available_kb = None;
    for line in text.lines() {
        let mut fields = line.split_whitespace();
        let (Some(key), Some(value)) = (fields.next(), fields.next()) else {
            continue;
        };
        match key {
            "MemTotal:" => total_kb = value.parse::<u64>().ok(),
            "MemAvailable:" => available_kb = value.parse::<u64>().ok(),
            _ => {}
        }
    }
    let total_kb = total_kb.filter(|kb| *kb > 0)?;
    let available_kb = available_kb?.min(total_kb);
    Some(MemInfo {
        total_mb: total_kb / 1024,
        available_mb: available_kb / 1024,
    })
}

/// A cgroup v2 `memory.max` value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CgroupMemoryMax {
    /// `max`: the cgroup sets no memory limit.
    Unlimited,
    /// A hard limit in bytes.
    Bytes(u64),
}

/// Parse a cgroup v2 `memory.max` file (`max` or a byte count); `None` when unparseable.
pub fn parse_cgroup_memory_max(text: &str) -> Option<CgroupMemoryMax> {
    let value = text.trim();
    if value == "max" {
        return Some(CgroupMemoryMax::Unlimited);
    }
    value.parse::<u64>().ok().map(CgroupMemoryMax::Bytes)
}

/// Parse a cgroup v2 `memory.current` file (bytes in use); `None` when unparseable.
pub fn parse_cgroup_memory_current(text: &str) -> Option<u64> {
    text.trim().parse::<u64>().ok()
}

/// The `some avg10` value of a PSI file (`/proc/pressure/memory`, `/proc/pressure/cpu`) in
/// hundredths of a percent (`some avg10=12.34 ...` -> `1234`), capped at
/// [`MAX_PSI_HUNDREDTHS`]. `None` without a parseable `some` line.
pub fn parse_psi_some_avg10(text: &str) -> Option<u32> {
    let line = text.lines().find(|line| line.starts_with("some "))?;
    let value = line
        .split_whitespace()
        .find_map(|field| field.strip_prefix("avg10="))?;
    parse_hundredths(value)
}

/// `"12.34"` -> `1234`: a non-negative decimal in hundredths, extra fractional digits
/// truncated, capped at [`MAX_PSI_HUNDREDTHS`].
fn parse_hundredths(text: &str) -> Option<u32> {
    let (whole, fraction) = text.split_once('.').unwrap_or((text, ""));
    let whole = whole.parse::<u32>().ok()?;
    let mut digits = fraction.chars();
    let tenths = digits.next().map_or(Some(0), |c| c.to_digit(10))?;
    let hundredths = digits.next().map_or(Some(0), |c| c.to_digit(10))?;
    let value = whole
        .checked_mul(100)?
        .checked_add(tenths * 10 + hundredths)?;
    Some(value.min(MAX_PSI_HUNDREDTHS))
}

/// One OS pressure reading.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PressureSample {
    /// Memory the jobs can use in total (host RAM, or the cgroup limit when lower), MiB.
    pub mem_total_mb: u64,
    /// Memory still available (host `MemAvailable`, or the cgroup headroom when lower), MiB.
    pub mem_available_mb: u64,
    /// PSI `memory` `some avg10`, hundredths of a percent (`0` when unavailable).
    pub mem_psi_hundredths: u32,
    /// PSI `cpu` `some avg10`, hundredths of a percent (`0` when unavailable).
    pub cpu_psi_hundredths: u32,
}

impl PressureSample {
    /// `mem_available_mb` as a whole percentage of `mem_total_mb` (`100` when the total is `0`).
    pub fn available_pct(&self) -> u64 {
        if self.mem_total_mb == 0 {
            return 100;
        }
        self.mem_available_mb
            .min(self.mem_total_mb)
            .saturating_mul(100)
            / self.mem_total_mb
    }
}

/// Combine the host reading with the cgroup v2 limit: a cgroup limit below the host RAM becomes
/// the total, and its headroom (`memory.max - memory.current`) caps the available memory.
pub fn combine_sample(
    host: MemInfo,
    cgroup_max: Option<CgroupMemoryMax>,
    cgroup_current_bytes: Option<u64>,
    mem_psi_hundredths: u32,
    cpu_psi_hundredths: u32,
) -> PressureSample {
    let mut total_mb = host.total_mb;
    let mut available_mb = host.available_mb;
    if let Some(CgroupMemoryMax::Bytes(limit_bytes)) = cgroup_max {
        let limit_mb = limit_bytes / MIB;
        if limit_mb < total_mb {
            total_mb = limit_mb;
            let used_mb = cgroup_current_bytes.unwrap_or(0) / MIB;
            available_mb = available_mb.min(limit_mb.saturating_sub(used_mb));
        }
    }
    PressureSample {
        mem_total_mb: total_mb,
        mem_available_mb: available_mb.min(total_mb),
        mem_psi_hundredths,
        cpu_psi_hundredths,
    }
}

/// Default `--memory-budget-mb`: `min(70% of host RAM, 80% of the cgroup v2 memory.max)`, the one
/// that is known when only one is, [`FALLBACK_STATIC_BUDGET_MB`] when neither is (at least `1`).
pub fn auto_static_budget_mb(
    host_total_mb: Option<u64>,
    cgroup_max: Option<CgroupMemoryMax>,
) -> u64 {
    let host = host_total_mb
        .filter(|mb| *mb > 0)
        .map(|mb| mb.saturating_mul(70) / 100);
    let cgroup = match cgroup_max {
        Some(CgroupMemoryMax::Bytes(bytes)) if bytes >= MIB => {
            Some((bytes / MIB).saturating_mul(80) / 100)
        }
        _ => None,
    };
    let budget = match (host, cgroup) {
        (Some(host), Some(cgroup)) => host.min(cgroup),
        (Some(only), None) | (None, Some(only)) => only,
        (None, None) => FALLBACK_STATIC_BUDGET_MB,
    };
    budget.max(1)
}

/// [`auto_static_budget_mb`] of THIS host: `/proc/meminfo` and this process's cgroup memory
/// limit on Linux ([`SystemPressureSampler::read_cgroup_max`]), `sysctl -n hw.memsize` where
/// there is no `/proc` (macOS / BSD), the physical RAM Windows reports, else the fallback.
pub fn detect_static_budget_mb() -> u64 {
    let sampler = SystemPressureSampler::default();
    let host_total_mb = sampler
        .read_meminfo()
        .map(|mem| mem.total_mb)
        .or_else(host_total_mb_from_sysctl)
        .or_else(host_total_mb_from_windows);
    auto_static_budget_mb(host_total_mb, sampler.read_cgroup_max())
}

/// Host RAM via `sysctl -n hw.memsize` (bytes), for hosts without `/proc/meminfo`.
fn host_total_mb_from_sysctl() -> Option<u64> {
    let output = std::process::Command::new("sysctl")
        .args(["-n", "hw.memsize"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let bytes = String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse::<u64>()
        .ok()?;
    Some(bytes / MIB).filter(|mb| *mb > 0)
}

/// Source of OS pressure readings (`None` = this host reports nothing).
pub trait PressureSampler: Send + Sync {
    fn sample(&self) -> Option<PressureSample>;
}

/// Production sampler: `<proc_root>/meminfo`, `<proc_root>/pressure/{memory,cpu}` and this
/// process's cgroup memory limit (defaults `/proc` and `/sys/fs/cgroup`), found through
/// `<proc_root>/self/cgroup`: cgroup v2 `memory.{max,current}` in the process's own cgroup or an
/// ancestor (a systemd `MemoryMax=` sits on the service's unit cgroup, not the root), else
/// cgroup v1 `memory/<path>/memory.{limit,usage}_in_bytes` (Ubuntu 20.04, Amazon Linux 2, a
/// `CentOS` 7 container). Yields `None` where `meminfo` is unreadable (macOS, Windows); missing PSI
/// or cgroup files read as "no pressure" / "no limit".
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SystemPressureSampler {
    proc_root: PathBuf,
    cgroup_root: PathBuf,
}

impl Default for SystemPressureSampler {
    fn default() -> Self {
        Self::with_roots("/proc", "/sys/fs/cgroup")
    }
}

impl SystemPressureSampler {
    /// A sampler over other roots (tests, containers mounting `/proc` elsewhere).
    pub fn with_roots(proc_root: impl Into<PathBuf>, cgroup_root: impl Into<PathBuf>) -> Self {
        Self {
            proc_root: proc_root.into(),
            cgroup_root: cgroup_root.into(),
        }
    }

    pub fn read_meminfo(&self) -> Option<MemInfo> {
        parse_meminfo(&read_text(&self.proc_root.join("meminfo"))?)
    }

    /// The memory limit binding this process (the tightest of its cgroup and ancestors).
    pub fn read_cgroup_max(&self) -> Option<CgroupMemoryMax> {
        self.read_cgroup_memory().map(|(max, _)| max)
    }

    /// `(limit, bytes in use)` of the cgroup whose limit binds this process: the tightest byte
    /// limit among its cgroup v2 dir and ancestors, else among the v1 `memory` ones; `Unlimited`
    /// when the files exist but set no limit; `None` without any cgroup memory file.
    fn read_cgroup_memory(&self) -> Option<(CgroupMemoryMax, Option<u64>)> {
        let cgroups = read_text(&self.proc_root.join("self").join("cgroup"))
            .map(|text| parse_proc_self_cgroup(&text))
            .unwrap_or_default();
        let v2 = cgroup_dirs(&self.cgroup_root, cgroups.v2.as_deref())
            .into_iter()
            .filter_map(|dir| {
                let max = parse_cgroup_memory_max(&read_text(&dir.join("memory.max"))?)?;
                let current = read_text(&dir.join("memory.current"))
                    .and_then(|text| parse_cgroup_memory_current(&text));
                Some((max, current))
            });
        let v1_mount = self.cgroup_root.join("memory");
        let v1 = cgroup_dirs(&v1_mount, cgroups.v1_memory.as_deref())
            .into_iter()
            .filter_map(|dir| {
                let max = parse_cgroup_v1_limit(&read_text(&dir.join("memory.limit_in_bytes"))?)?;
                let current = read_text(&dir.join("memory.usage_in_bytes"))
                    .and_then(|text| parse_cgroup_memory_current(&text));
                Some((max, current))
            });
        tightest(v2).or_else(|| tightest(v1))
    }

    fn read_psi(&self, resource: &str) -> u32 {
        read_text(&self.proc_root.join("pressure").join(resource))
            .and_then(|text| parse_psi_some_avg10(&text))
            .unwrap_or(0)
    }
}

impl PressureSampler for SystemPressureSampler {
    fn sample(&self) -> Option<PressureSample> {
        let host = self.read_meminfo()?;
        let (max, current) = self
            .read_cgroup_memory()
            .map_or((None, None), |(max, current)| (Some(max), current));
        Some(combine_sample(
            host,
            max,
            current,
            self.read_psi("memory"),
            self.read_psi("cpu"),
        ))
    }
}

fn read_text(path: &Path) -> Option<String> {
    std::fs::read_to_string(path).ok()
}

/// Scripted sampler for the DST and unit tests: returns whatever was last [`set`](Self::set).
#[derive(Debug, Default)]
pub struct FakePressureSampler {
    current: Mutex<Option<PressureSample>>,
}

impl FakePressureSampler {
    pub fn new(sample: Option<PressureSample>) -> Self {
        Self {
            current: Mutex::new(sample),
        }
    }

    pub fn set(&self, sample: Option<PressureSample>) {
        *self.current.lock().unwrap_or_else(PoisonError::into_inner) = sample;
    }
}

impl PressureSampler for FakePressureSampler {
    fn sample(&self) -> Option<PressureSample> {
        *self.current.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Pressure level of one tick (`sace_pressure_level`: Green `0`, Yellow `1`, Red `2`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub enum PressureLevel {
    #[default]
    Green,
    Yellow,
    Red,
}

impl PressureLevel {
    pub const fn gauge(self) -> u64 {
        match self {
            Self::Green => 0,
            Self::Yellow => 1,
            Self::Red => 2,
        }
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::Green => "green",
            Self::Yellow => "yellow",
            Self::Red => "red",
        }
    }
}

/// Classification thresholds (percentages of available memory; PSI in hundredths).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PressureThresholds {
    /// Below this share of available memory: at least Yellow.
    pub yellow_available_pct: u64,
    /// Below this share of available memory: Red.
    pub red_available_pct: u64,
    /// Memory PSI `some avg10` at or above this: at least Yellow.
    pub yellow_mem_psi: u32,
    /// Memory PSI `some avg10` at or above this: Red.
    pub red_mem_psi: u32,
    /// CPU PSI `some avg10` at or above this: at least Yellow.
    pub yellow_cpu_psi: u32,
}

impl Default for PressureThresholds {
    fn default() -> Self {
        Self {
            yellow_available_pct: 30,
            red_available_pct: 15,
            yellow_mem_psi: 1_000,
            red_mem_psi: 4_000,
            yellow_cpu_psi: 8_000,
        }
    }
}

impl PressureThresholds {
    pub fn classify(&self, sample: &PressureSample) -> PressureLevel {
        let available = sample.available_pct();
        if available < self.red_available_pct || sample.mem_psi_hundredths >= self.red_mem_psi {
            PressureLevel::Red
        } else if available < self.yellow_available_pct
            || sample.mem_psi_hundredths >= self.yellow_mem_psi
            || sample.cpu_psi_hundredths >= self.yellow_cpu_psi
        {
            PressureLevel::Yellow
        } else {
            PressureLevel::Green
        }
    }
}

/// Yellow multiplicative decrease: `effective * 7 / 10` per tick.
const YELLOW_DECREASE_NUM: u64 = 7;

const YELLOW_DECREASE_DEN: u64 = 10;

/// Yellow never shrinks the budget below this share of the static budget (Red alone closes it).
const YELLOW_FLOOR_PCT: u64 = 25;

/// Smallest additive-increase step (the step is `static / 16`, at least this).
const MIN_ADDITIVE_STEP_MB: u64 = 256;

/// AIMD auto-throttle of the heavy-lane admission budget, one [`tick`](Self::tick) per sample.
/// The effective budget always stays within `0..=static_budget_mb`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PressureController {
    static_budget_mb: u64,
    effective_budget_mb: u64,
    additive_step_mb: u64,
    thresholds: PressureThresholds,
    level: PressureLevel,
}

impl PressureController {
    pub fn new(static_budget_mb: u64) -> Self {
        Self::with_thresholds(static_budget_mb, PressureThresholds::default())
    }

    pub fn with_thresholds(static_budget_mb: u64, thresholds: PressureThresholds) -> Self {
        Self {
            static_budget_mb,
            effective_budget_mb: static_budget_mb,
            additive_step_mb: (static_budget_mb / 16).max(MIN_ADDITIVE_STEP_MB),
            thresholds,
            level: PressureLevel::Green,
        }
    }

    pub fn static_budget_mb(&self) -> u64 {
        self.static_budget_mb
    }

    pub fn effective_budget_mb(&self) -> u64 {
        self.effective_budget_mb
    }

    pub fn additive_step_mb(&self) -> u64 {
        self.additive_step_mb
    }

    pub fn level(&self) -> PressureLevel {
        self.level
    }

    /// Classify `sample` (no sample = Green) and move the effective budget:
    /// Green adds one step up to the static budget; Yellow cuts it to 70% per tick down to
    /// [`YELLOW_FLOOR_PCT`] of the static budget (or climbs back toward that floor, one step per
    /// tick, after Red); Red sets it to `0`.
    pub fn tick(&mut self, sample: Option<&PressureSample>) -> PressureLevel {
        let level = sample.map_or(PressureLevel::Green, |s| self.thresholds.classify(s));
        let current = self.effective_budget_mb;
        self.effective_budget_mb = match level {
            PressureLevel::Green => current
                .saturating_add(self.additive_step_mb)
                .min(self.static_budget_mb),
            PressureLevel::Yellow => {
                let floor = self.static_budget_mb / 100 * YELLOW_FLOOR_PCT
                    + self.static_budget_mb % 100 * YELLOW_FLOOR_PCT / 100;
                if current > floor {
                    (current / YELLOW_DECREASE_DEN * YELLOW_DECREASE_NUM
                        + current % YELLOW_DECREASE_DEN * YELLOW_DECREASE_NUM / YELLOW_DECREASE_DEN)
                        .max(floor)
                } else {
                    current.saturating_add(self.additive_step_mb).min(floor)
                }
            }
            PressureLevel::Red => 0,
        };
        self.level = level;
        level
    }

    /// [`tick`](Self::tick), then publish the level and effective budget to `scheduler`.
    pub fn tick_and_apply(
        &mut self,
        sample: Option<&PressureSample>,
        scheduler: &LaneScheduler,
    ) -> PressureLevel {
        let level = self.tick(sample);
        scheduler.set_pressure(level, self.effective_budget_mb);
        level
    }
}

/// `serve`'s closed pressure loop: every [`SAMPLE_INTERVAL_MS`] read `sampler` and let the AIMD
/// [`PressureController`] move `scheduler`'s effective heavy-lane budget, until `stop` changes
/// (or its sender is dropped). Level changes are logged to stderr.
pub async fn run_pressure_loop(
    scheduler: Arc<LaneScheduler>,
    sampler: impl PressureSampler,
    mut stop: tokio::sync::watch::Receiver<bool>,
) {
    let mut controller = PressureController::new(scheduler.static_budget_mb());
    let mut ticker = tokio::time::interval(std::time::Duration::from_millis(SAMPLE_INTERVAL_MS));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut last = controller.level();
    loop {
        tokio::select! {
            _tick = ticker.tick() => {
                let level = controller.tick_and_apply(sampler.sample().as_ref(), &scheduler);
                if level != last {
                    eprintln!(
                        "sace-server: memory pressure {} -> {} (heavy-lane budget {} / {} MiB)",
                        last.name(),
                        level.name(),
                        controller.effective_budget_mb(),
                        controller.static_budget_mb(),
                    );
                    last = level;
                }
            }
            _changed = stop.changed() => break,
        }
    }
}

/// A cgroup v1 `memory.limit_in_bytes` at or above this is the kernel's "no limit"
/// (`PAGE_COUNTER_MAX` rounded to the page size, e.g. `9223372036854771712`).
const CGROUP_V1_UNLIMITED: u64 = 1 << 60;

/// Parse a cgroup v1 `memory.limit_in_bytes` file; a huge value means unlimited.
pub fn parse_cgroup_v1_limit(text: &str) -> Option<CgroupMemoryMax> {
    let bytes = text.trim().parse::<u64>().ok()?;
    Some(if bytes >= CGROUP_V1_UNLIMITED {
        CgroupMemoryMax::Unlimited
    } else {
        CgroupMemoryMax::Bytes(bytes)
    })
}

/// This process's cgroups, from `/proc/self/cgroup`: the v2 path (`0::/system.slice/x.service`)
/// and the v1 `memory` controller's path (`4:memory:/docker/<id>`), each without the leading `/`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProcCgroups {
    /// cgroup v2 (unified hierarchy) path.
    pub v2: Option<String>,
    /// cgroup v1 `memory` controller path.
    pub v1_memory: Option<String>,
}

/// Parse `/proc/self/cgroup` (`<id>:<controllers>:<path>` lines).
pub fn parse_proc_self_cgroup(text: &str) -> ProcCgroups {
    let mut cgroups = ProcCgroups::default();
    for line in text.lines() {
        let mut fields = line.splitn(3, ':');
        let (Some(id), Some(controllers), Some(path)) =
            (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        let path = path.trim().trim_start_matches('/').to_string();
        if id == "0" && controllers.is_empty() {
            cgroups.v2 = Some(path);
        } else if controllers.split(',').any(|c| c == "memory") {
            cgroups.v1_memory = Some(path);
        }
    }
    cgroups
}

/// The directories whose memory limit binds a process in cgroup `relative` of the hierarchy
/// mounted at `mount`: its own cgroup, then each ancestor up to `mount` itself (a cgroup
/// namespace shows the process at `/`, so `mount` alone is checked then).
fn cgroup_dirs(mount: &Path, relative: Option<&str>) -> Vec<PathBuf> {
    let relative = Path::new(relative.unwrap_or_default());
    relative
        .ancestors()
        .map(|dir| mount.join(dir))
        .filter(|dir| dir.starts_with(mount))
        .collect()
}

/// The reading with the lowest byte limit, else the first (unlimited) one.
fn tightest(
    readings: impl Iterator<Item = (CgroupMemoryMax, Option<u64>)>,
) -> Option<(CgroupMemoryMax, Option<u64>)> {
    readings.reduce(|best, next| match (best.0, next.0) {
        (CgroupMemoryMax::Unlimited, CgroupMemoryMax::Bytes(_)) => next,
        (CgroupMemoryMax::Bytes(a), CgroupMemoryMax::Bytes(b)) if b < a => next,
        _ => best,
    })
}

/// Host RAM on Windows (bytes from CIM's `Win32_ComputerSystem`), read once at startup through
/// PowerShell, so the budget is not the static fallback there. `None` elsewhere.
fn host_total_mb_from_windows() -> Option<u64> {
    if !cfg!(windows) {
        return None;
    }
    let output = std::process::Command::new("powershell")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "(Get-CimInstance Win32_ComputerSystem).TotalPhysicalMemory",
        ])
        .stdin(std::process::Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let bytes = String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse::<u64>()
        .ok()?;
    Some(bytes / MIB).filter(|mb| *mb > 0)
}

#[cfg(test)]
mod loop_tests {
    use super::{FakePressureSampler, PressureLevel, PressureSample, run_pressure_loop};
    use crate::scheduler::LaneScheduler;
    use std::sync::Arc;

    /// The real async loop: a Red reading closes the heavy lanes within a tick, the stop signal
    /// ends the task.
    #[tokio::test]
    async fn pressure_loop_applies_samples_until_stopped() {
        let scheduler = Arc::new(LaneScheduler::new(8192, 2));
        let red = PressureSample {
            mem_total_mb: 16_000,
            mem_available_mb: 800,
            mem_psi_hundredths: 0,
            cpu_psi_hundredths: 0,
        };
        let (stop, stopped) = tokio::sync::watch::channel(false);
        let task = tokio::spawn(run_pressure_loop(
            Arc::clone(&scheduler),
            FakePressureSampler::new(Some(red)),
            stopped,
        ));
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        let snap = scheduler.snapshot();
        assert_eq!(snap.level, PressureLevel::Red);
        assert_eq!(snap.effective_budget_mb, 0);
        assert!(scheduler.try_admit_compile().is_err());
        drop(scheduler.admit_fast());
        stop.send_replace(true);
        task.await.unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::{
        CgroupMemoryMax, FALLBACK_STATIC_BUDGET_MB, FakePressureSampler, MIB, MemInfo,
        PressureController, PressureLevel, PressureSample, PressureSampler, PressureThresholds,
        ProcCgroups, SystemPressureSampler, auto_static_budget_mb, combine_sample,
        detect_static_budget_mb, parse_cgroup_memory_current, parse_cgroup_memory_max,
        parse_cgroup_v1_limit, parse_meminfo, parse_proc_self_cgroup, parse_psi_some_avg10,
    };
    use crate::scheduler::{LaneScheduler, TestClass};
    use std::sync::Arc;

    /// Verbatim shape of a Linux 6.x `/proc/meminfo` head.
    const MEMINFO: &str = "MemTotal:       16303428 kB\nMemFree:          501234 kB\nMemAvailable:    8151714 kB\nBuffers:          123456 kB\nCached:          4567890 kB\nSwapCached:            0 kB\nSwapTotal:       2097148 kB\n";
    /// Verbatim shape of `/proc/pressure/memory`.
    const PSI_MEMORY: &str = "some avg10=12.34 avg60=5.00 avg300=1.25 total=987654\nfull avg10=3.10 avg60=1.00 avg300=0.50 total=123456\n";
    /// `/proc/pressure/cpu` on kernels without a `full` line.
    const PSI_CPU: &str = "some avg10=0.07 avg60=0.10 avg300=0.00 total=42\n";

    fn sample(total: u64, available: u64, mem_psi: u32, cpu_psi: u32) -> PressureSample {
        PressureSample {
            mem_total_mb: total,
            mem_available_mb: available,
            mem_psi_hundredths: mem_psi,
            cpu_psi_hundredths: cpu_psi,
        }
    }

    #[test]
    fn pressure_parses_real_proc_meminfo() {
        let mem = parse_meminfo(MEMINFO).unwrap();
        assert_eq!(mem.total_mb, 16_303_428 / 1024);
        assert_eq!(mem.available_mb, 8_151_714 / 1024);
        assert_eq!(parse_meminfo("MemFree: 1 kB\n"), None);
        assert_eq!(parse_meminfo("MemTotal: 0 kB\nMemAvailable: 0 kB\n"), None);
        assert_eq!(
            parse_meminfo("MemTotal: 1024 kB\nMemAvailable: 4096 kB\n").map(|m| m.available_mb),
            Some(1),
            "MemAvailable is clamped to MemTotal"
        );
    }

    #[test]
    fn pressure_parses_psi_some_avg10_as_hundredths() {
        assert_eq!(parse_psi_some_avg10(PSI_MEMORY), Some(1234));
        assert_eq!(parse_psi_some_avg10(PSI_CPU), Some(7));
        assert_eq!(
            parse_psi_some_avg10("some avg10=100.00 avg60=0 total=0"),
            Some(10_000)
        );
        assert_eq!(
            parse_psi_some_avg10("some avg10=250.5 avg60=0"),
            Some(10_000)
        );
        assert_eq!(parse_psi_some_avg10("some avg10=5 avg60=0"), Some(500));
        assert_eq!(parse_psi_some_avg10("some avg10=1.239 avg60=0"), Some(123));
        assert_eq!(parse_psi_some_avg10("full avg10=1.00 avg60=0"), None);
        assert_eq!(parse_psi_some_avg10("some avg10=x.y avg60=0"), None);
    }

    #[test]
    fn pressure_parses_cgroup_v2_memory_files() {
        assert_eq!(
            parse_cgroup_memory_max("max\n"),
            Some(CgroupMemoryMax::Unlimited)
        );
        assert_eq!(
            parse_cgroup_memory_max("8589934592\n"),
            Some(CgroupMemoryMax::Bytes(8_589_934_592))
        );
        assert_eq!(parse_cgroup_memory_max("lots"), None);
        assert_eq!(
            parse_cgroup_memory_current("1073741824\n"),
            Some(1_073_741_824)
        );
        assert_eq!(parse_cgroup_memory_current(""), None);
    }

    #[test]
    fn pressure_cgroup_limit_caps_total_and_available() {
        let host = MemInfo {
            total_mb: 65_536,
            available_mb: 60_000,
        };
        let capped = combine_sample(
            host,
            Some(CgroupMemoryMax::Bytes(8 * 1024 * MIB)),
            Some(6 * 1024 * MIB),
            0,
            0,
        );
        assert_eq!(capped.mem_total_mb, 8192);
        assert_eq!(capped.mem_available_mb, 2048);
        assert_eq!(capped.available_pct(), 25);
        let unlimited = combine_sample(host, Some(CgroupMemoryMax::Unlimited), None, 0, 0);
        assert_eq!(unlimited.mem_total_mb, 65_536);
        assert_eq!(unlimited.mem_available_mb, 60_000);
        assert_eq!(PressureSample::default().available_pct(), 100);
    }

    #[test]
    fn pressure_auto_static_budget_is_min_of_host_and_cgroup() {
        assert_eq!(auto_static_budget_mb(Some(16_000), None), 11_200);
        assert_eq!(
            auto_static_budget_mb(Some(16_000), Some(CgroupMemoryMax::Bytes(4096 * MIB))),
            3276
        );
        assert_eq!(
            auto_static_budget_mb(Some(16_000), Some(CgroupMemoryMax::Unlimited)),
            11_200
        );
        assert_eq!(
            auto_static_budget_mb(None, Some(CgroupMemoryMax::Bytes(10_000 * MIB))),
            8000
        );
        assert_eq!(auto_static_budget_mb(None, None), FALLBACK_STATIC_BUDGET_MB);
        assert!(detect_static_budget_mb() >= 1);
    }

    #[test]
    fn proc_self_cgroup_names_the_v2_and_v1_memory_paths() {
        assert_eq!(
            parse_proc_self_cgroup("0::/system.slice/sace.service\n"),
            ProcCgroups {
                v2: Some("system.slice/sace.service".into()),
                v1_memory: None,
            }
        );
        assert_eq!(
            parse_proc_self_cgroup(
                "12:pids:/docker/abc\n4:cpuacct,memory:/docker/abc\n1:name=systemd:/docker/abc\n"
            ),
            ProcCgroups {
                v2: None,
                v1_memory: Some("docker/abc".into()),
            }
        );
        assert_eq!(parse_proc_self_cgroup("0::/\n").v2, Some(String::new()));
        assert_eq!(parse_proc_self_cgroup("garbage"), ProcCgroups::default());
        assert_eq!(
            parse_cgroup_v1_limit("536870912\n"),
            Some(CgroupMemoryMax::Bytes(536_870_912))
        );
        assert_eq!(
            parse_cgroup_v1_limit("9223372036854771712\n"),
            Some(CgroupMemoryMax::Unlimited)
        );
        assert_eq!(parse_cgroup_v1_limit("max"), None);
    }

    /// #221: a systemd `MemoryMax=` on the service's own (non-root) cgroup, and a cgroup v1
    /// container limit, both bind the budget.
    #[test]
    fn pressure_system_sampler_finds_non_root_v2_and_v1_limits() {
        let root = std::env::temp_dir().join(format!(
            "sace-pressure-cgroups-{}-{}",
            std::process::id(),
            line!()
        ));
        let proc_root = root.join("proc");
        let cgroup_root = root.join("cgroup");
        let service = cgroup_root.join("system.slice/sace.service");
        std::fs::create_dir_all(proc_root.join("self")).unwrap();
        std::fs::create_dir_all(&service).unwrap();
        std::fs::write(proc_root.join("meminfo"), MEMINFO).unwrap();
        std::fs::write(
            proc_root.join("self/cgroup"),
            "0::/system.slice/sace.service\n",
        )
        .unwrap();
        std::fs::write(cgroup_root.join("system.slice/memory.max"), "max\n").unwrap();
        std::fs::write(service.join("memory.max"), "1073741824\n").unwrap();
        std::fs::write(service.join("memory.current"), "104857600\n").unwrap();
        let sampler = SystemPressureSampler::with_roots(&proc_root, &cgroup_root);
        assert_eq!(
            sampler.read_cgroup_max(),
            Some(CgroupMemoryMax::Bytes(1_073_741_824))
        );
        let got = sampler.sample().unwrap();
        assert_eq!(got.mem_total_mb, 1024);
        assert_eq!(got.mem_available_mb, 924);

        // cgroup v1 inside a container: `/proc/self/cgroup` names the host-side path, the
        // namespaced mount shows the container's own cgroup at the controller root.
        let v1_root = root.join("cgroup-v1");
        std::fs::create_dir_all(v1_root.join("memory")).unwrap();
        std::fs::write(proc_root.join("self/cgroup"), "4:memory:/docker/abc\n").unwrap();
        std::fs::write(v1_root.join("memory/memory.limit_in_bytes"), "536870912\n").unwrap();
        std::fs::write(v1_root.join("memory/memory.usage_in_bytes"), "0\n").unwrap();
        let v1 = SystemPressureSampler::with_roots(&proc_root, &v1_root);
        assert_eq!(
            v1.read_cgroup_max(),
            Some(CgroupMemoryMax::Bytes(536_870_912))
        );
        assert_eq!(v1.sample().unwrap().mem_total_mb, 512);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn pressure_system_sampler_reads_proc_and_cgroup_roots() {
        let root = std::env::temp_dir().join(format!(
            "sace-pressure-sampler-{}-{}",
            std::process::id(),
            line!()
        ));
        let proc_root = root.join("proc");
        let cgroup_root = root.join("cgroup");
        std::fs::create_dir_all(proc_root.join("pressure")).unwrap();
        std::fs::create_dir_all(&cgroup_root).unwrap();
        std::fs::write(proc_root.join("meminfo"), MEMINFO).unwrap();
        std::fs::write(proc_root.join("pressure").join("memory"), PSI_MEMORY).unwrap();
        std::fs::write(proc_root.join("pressure").join("cpu"), PSI_CPU).unwrap();
        std::fs::write(cgroup_root.join("memory.max"), "8589934592\n").unwrap();
        std::fs::write(cgroup_root.join("memory.current"), "2147483648\n").unwrap();

        let sampler = SystemPressureSampler::with_roots(&proc_root, &cgroup_root);
        let got = sampler.sample().unwrap();
        assert_eq!(got.mem_total_mb, 8192);
        assert_eq!(got.mem_available_mb, 6144);
        assert_eq!(got.mem_psi_hundredths, 1234);
        assert_eq!(got.cpu_psi_hundredths, 7);
        assert_eq!(
            sampler.read_cgroup_max(),
            Some(CgroupMemoryMax::Bytes(8_589_934_592))
        );

        std::fs::remove_file(proc_root.join("pressure").join("memory")).unwrap();
        std::fs::write(cgroup_root.join("memory.max"), "max\n").unwrap();
        let no_psi = sampler.sample().unwrap();
        assert_eq!(
            no_psi.mem_psi_hundredths, 0,
            "missing PSI reads as no pressure"
        );
        assert_eq!(no_psi.mem_total_mb, 16_303_428 / 1024);

        let missing = SystemPressureSampler::with_roots(root.join("nope"), root.join("nope"));
        assert_eq!(
            missing.sample(),
            None,
            "no /proc (macOS, Windows): no sample"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn pressure_thresholds_classify_green_yellow_red() {
        let t = PressureThresholds::default();
        assert_eq!(t.classify(&sample(1000, 500, 0, 0)), PressureLevel::Green);
        assert_eq!(t.classify(&sample(1000, 300, 0, 0)), PressureLevel::Green);
        assert_eq!(t.classify(&sample(1000, 299, 0, 0)), PressureLevel::Yellow);
        assert_eq!(t.classify(&sample(1000, 150, 0, 0)), PressureLevel::Yellow);
        assert_eq!(t.classify(&sample(1000, 149, 0, 0)), PressureLevel::Red);
        assert_eq!(
            t.classify(&sample(1000, 900, 1000, 0)),
            PressureLevel::Yellow
        );
        assert_eq!(
            t.classify(&sample(1000, 900, 0, 8000)),
            PressureLevel::Yellow
        );
        assert_eq!(t.classify(&sample(1000, 900, 4000, 0)), PressureLevel::Red);
        assert_eq!(PressureLevel::Red.gauge(), 2);
        assert_eq!(PressureLevel::Yellow.name(), "yellow");
    }

    /// Green -> Yellow -> Red -> Green: multiplicative decrease to the Yellow floor, `0` on Red
    /// (heavy lanes `429`, `FastAst` open), then additive recovery that never overshoots.
    #[test]
    fn pressure_aimd_controller_green_yellow_red_green() {
        let scheduler = Arc::new(LaneScheduler::new(8192, 2));
        let mut c = PressureController::new(8192);
        assert_eq!(c.additive_step_mb(), 512);
        let green = sample(16_000, 12_000, 0, 0);
        let yellow = sample(16_000, 3_000, 0, 0);
        let red = sample(16_000, 1_000, 0, 0);

        assert_eq!(
            c.tick_and_apply(Some(&green), &scheduler),
            PressureLevel::Green
        );
        assert_eq!(c.effective_budget_mb(), 8192);

        let mut yellow_steps = Vec::new();
        for _ in 0..5 {
            assert_eq!(
                c.tick_and_apply(Some(&yellow), &scheduler),
                PressureLevel::Yellow
            );
            yellow_steps.push(c.effective_budget_mb());
        }
        assert_eq!(yellow_steps, vec![5734, 4013, 2809, 2048, 2048]);
        assert_eq!(scheduler.snapshot().effective_budget_mb, 2048);
        assert_eq!(
            scheduler
                .try_admit_test(TestClass::Cargo)
                .unwrap_err()
                .reason,
            crate::scheduler::RejectReason::TestShedUnderPressure
        );

        assert_eq!(c.tick_and_apply(Some(&red), &scheduler), PressureLevel::Red);
        assert_eq!(c.effective_budget_mb(), 0);
        assert!(scheduler.try_admit_compile().is_err());
        let fast = scheduler.admit_fast();
        drop(fast);

        assert_eq!(
            c.tick_and_apply(Some(&yellow), &scheduler),
            PressureLevel::Yellow
        );
        assert_eq!(
            c.effective_budget_mb(),
            512,
            "Yellow after Red climbs toward its floor"
        );

        let mut previous = c.effective_budget_mb();
        for _ in 0..32 {
            c.tick_and_apply(Some(&green), &scheduler);
            let now = c.effective_budget_mb();
            assert!(now >= previous && now - previous <= 512 && now <= 8192);
            previous = now;
        }
        assert_eq!(c.effective_budget_mb(), 8192);
        assert_eq!(c.tick(None), PressureLevel::Green, "no OS data: Green");
        assert_eq!(c.static_budget_mb(), 8192);
        assert_eq!(c.level(), PressureLevel::Green);
        assert!(scheduler.try_admit_compile().is_ok());
    }

    #[test]
    fn pressure_fake_sampler_replays_what_was_set() {
        let fake = FakePressureSampler::new(None);
        assert_eq!(fake.sample(), None);
        let s = sample(100, 10, 0, 0);
        fake.set(Some(s));
        assert_eq!(fake.sample(), Some(s));
        let boxed: Box<dyn PressureSampler> = Box::new(fake);
        assert_eq!(boxed.sample(), Some(s));
    }
}
