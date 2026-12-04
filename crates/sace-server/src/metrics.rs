//! Lock-free atomic Prometheus `/metrics` exporter and per-agent token-bucket rate limiter.

use crate::AppState;
use axum::{
    Json, Router,
    extract::State,
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use serde_json::json;
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, TryLockError};

/// Server-wide lock-free telemetry: monotonic counters, up/down gauges and latency
/// histograms, rendered in Prometheus text exposition format at `GET /metrics`.
///
/// Every request-path field is a plain atomic, so recording a sample never takes a lock;
/// only the process sampler and its per-label breakdown use mutexes.
#[derive(Debug, Default)]
pub struct ServerMetrics {
    pub requests_total: AtomicU64,
    pub reads_total: AtomicU64,
    pub writes_total: AtomicU64,
    pub commits_total: AtomicU64,
    pub commits_failed_total: AtomicU64,
    pub conflicts_total: AtomicU64,
    pub rate_limited_total: AtomicU64,
    pub idempotency_hits_total: AtomicU64,
    pub leases_reaped_total: AtomicU64,
    pub active_txs_gauge: AtomicU64,
    pub compiler_queue_depth_gauge: AtomicU64,
    pub sse_subscribers_gauge: AtomicU64,
    /// Resident set size of this process in bytes, refreshed on `GET /metrics` scrapes.
    pub process_rss_bytes_gauge: AtomicU64,
    /// Cumulative user + system CPU time of this process in microseconds, refreshed on
    /// `GET /metrics` scrapes and never moved backwards.
    pub process_cpu_micros_total: AtomicU64,
    /// Resident set size of the `sace-server` process alone (no descendants) in bytes.
    pub server_rss_bytes_gauge: AtomicU64,
    /// Summed resident set size of every live descendant (adapter) process in bytes.
    pub adapters_rss_bytes_gauge: AtomicU64,
    /// Number of live descendant processes found by the last process sample.
    pub adapter_process_count_gauge: AtomicU64,
    /// Descendants grouped by readable label, largest RSS first (last process sample).
    adapter_groups: Mutex<Vec<ProcessGroupUsage>>,
    /// Start of the last process sample. Scrapes use a nonblocking lock so only one can
    /// sample the host at a time even if the query spans several refresh intervals.
    process_sampled_at_ms: Mutex<Option<u64>>,
    pub read_duration_ms: LatencyHistogram,
    pub commit_duration_ms: LatencyHistogram,
}

impl ServerMetrics {
    pub fn new() -> Self {
        Self::default()
    }

    /// Add one to a counter or gauge.
    pub fn inc(metric: &AtomicU64) {
        metric.fetch_add(1, Ordering::Relaxed);
    }

    /// Subtract one from a gauge, saturating at zero so an unmatched decrement can never
    /// wrap the gauge around to `u64::MAX`.
    pub fn dec(gauge: &AtomicU64) {
        // `Err` only means the gauge was already zero, which is exactly the saturation we want.
        let _ = gauge.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |v| v.checked_sub(1));
    }

    /// Overwrite a gauge with a freshly sampled value (e.g. a queue depth).
    pub fn set(gauge: &AtomicU64, value: u64) {
        gauge.store(value, Ordering::Relaxed);
    }

    /// Refresh process-tree RSS and CPU at most once per sampling interval.
    /// Status and Prometheus scrapes run this on a blocking thread. A failed
    /// sample retains the last values. Returns whether a sample was recorded.
    pub fn refresh_process_sample(&self, now_ms: u64) -> bool {
        let mut last_sample = match self.process_sampled_at_ms.try_lock() {
            Ok(last_sample) => last_sample,
            Err(TryLockError::Poisoned(error)) => error.into_inner(),
            Err(TryLockError::WouldBlock) => return false,
        };
        if last_sample.is_some_and(|last| now_ms.abs_diff(last) < PROCESS_SAMPLE_MIN_INTERVAL_MS) {
            return false;
        }
        *last_sample = Some(now_ms);
        let Some(sample) = sample_process() else {
            return false;
        };
        Self::set(&self.process_rss_bytes_gauge, sample.rss_bytes);
        Self::set(&self.server_rss_bytes_gauge, sample.server_rss_bytes);
        Self::set(&self.adapters_rss_bytes_gauge, sample.adapters_rss_bytes);
        Self::set(
            &self.adapter_process_count_gauge,
            sample.adapter_process_count,
        );
        self.process_cpu_micros_total
            .fetch_max(sample.cpu_micros, Ordering::Relaxed);
        *self
            .adapter_groups
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = sample.adapter_groups;
        true
    }

    /// Descendant processes of the last process sample grouped by readable label (e.g.
    /// `node (adapters/ts)`), largest RSS first; empty until the first sample.
    #[must_use]
    pub fn adapter_groups(&self) -> Vec<ProcessGroupUsage> {
        self.adapter_groups
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Render every metric in Prometheus text exposition format (`version=0.0.4`).
    pub fn render_prometheus(&self) -> String {
        let counters: [(&str, &str, &AtomicU64); 9] = [
            (
                "sace_requests_total",
                "HTTP/MCP requests received.",
                &self.requests_total,
            ),
            (
                "sace_reads_total",
                "Read operations served.",
                &self.reads_total,
            ),
            (
                "sace_writes_total",
                "Write operations staged.",
                &self.writes_total,
            ),
            (
                "sace_commits_total",
                "Transactions committed.",
                &self.commits_total,
            ),
            (
                "sace_commits_failed_total",
                "Commit attempts that failed validation or storage.",
                &self.commits_failed_total,
            ),
            (
                "sace_conflicts_total",
                "Commit conflicts detected.",
                &self.conflicts_total,
            ),
            (
                "sace_rate_limited_total",
                "Requests rejected with 429 by the per-agent rate limiter.",
                &self.rate_limited_total,
            ),
            (
                "sace_idempotency_hits_total",
                "Requests answered from the idempotency cache.",
                &self.idempotency_hits_total,
            ),
            (
                "sace_leases_reaped_total",
                "Expired transaction leases reaped.",
                &self.leases_reaped_total,
            ),
        ];
        let gauges: [(&str, &str, &AtomicU64); 4] = [
            (
                "sace_active_txs",
                "Currently open transactions.",
                &self.active_txs_gauge,
            ),
            (
                "sace_compiler_queue_depth",
                "Jobs waiting in the compiler queue.",
                &self.compiler_queue_depth_gauge,
            ),
            (
                "sace_sse_subscribers",
                "Connected SSE subscribers.",
                &self.sse_subscribers_gauge,
            ),
            (
                "sace_process_rss_bytes",
                "Resident set size of the server process in bytes.",
                &self.process_rss_bytes_gauge,
            ),
        ];
        let mut out = String::with_capacity(4096);
        // `fmt::Write` for `String` is infallible, so the discarded results can never be `Err`.
        for (kind, family) in [("counter", &counters[..]), ("gauge", &gauges[..])] {
            for &(name, help, value) in family {
                let _ = writeln!(out, "# HELP {name} {help}");
                let _ = writeln!(out, "# TYPE {name} {kind}");
                let _ = writeln!(out, "{name} {}", value.load(Ordering::Relaxed));
            }
        }
        // Integer microseconds rendered as `<secs>.<micros>`: exact, no float rounding.
        let cpu_micros = self.process_cpu_micros_total.load(Ordering::Relaxed);
        let _ = writeln!(
            out,
            "# HELP sace_process_cpu_seconds_total User + system CPU time of the server process in seconds."
        );
        let _ = writeln!(out, "# TYPE sace_process_cpu_seconds_total counter");
        let _ = writeln!(
            out,
            "sace_process_cpu_seconds_total {}.{:06}",
            cpu_micros / 1_000_000,
            cpu_micros % 1_000_000
        );
        self.read_duration_ms.render_prometheus(
            &mut out,
            "sace_read_duration_ms",
            "Read request latency in milliseconds.",
        );
        self.commit_duration_ms.render_prometheus(
            &mut out,
            "sace_commit_duration_ms",
            "Commit latency in milliseconds.",
        );
        out
    }
}

async fn metrics_handler(State(state): State<AppState>) -> Response {
    let metrics = Arc::clone(&state.metrics);
    let now_ms = state.clock.now_ms();
    // Sampling may spawn `ps`, so keep it off the async workers. A failed join only loses
    // this refresh; the last cached process values are still served.
    let _ = tokio::task::spawn_blocking(move || metrics.refresh_process_sample(now_ms)).await;
    // The reaper can be waiting for a busy repo. Sample only open pools and read the
    // queue/permit counters directly so a scrape never waits for repo maintenance.
    let mut queued = 0usize;
    let mut active = 0usize;
    for handle in state.registry.open_repo_handles_snapshot() {
        let pool = handle.compiler_pool();
        queued = queued.saturating_add(pool.queued());
        active = active.saturating_add(pool.active_workers());
    }
    ServerMetrics::set(
        &state.metrics.compiler_queue_depth_gauge,
        u64::try_from(queued).unwrap_or(u64::MAX),
    );
    // Lane scheduler gauges / 429 counters (issue #101) follow the server counters.
    let mut body = state.metrics.render_prometheus();
    let _ = writeln!(
        body,
        "# HELP sace_compiler_active_workers Leased compiler workers and validations on dedicated adapters.\n\
         # TYPE sace_compiler_active_workers gauge\n\
         sace_compiler_active_workers {active}"
    );
    state
        .registry
        .config()
        .scheduler
        .render_prometheus(&mut body);
    ([(header::CONTENT_TYPE, PROMETHEUS_CONTENT_TYPE)], body).into_response()
}

/// Mount Prometheus `/metrics`.
pub fn routes() -> Router<AppState> {
    Router::new().route("/metrics", get(metrics_handler))
}

/// Inclusive upper bounds (milliseconds) of the finite latency buckets; a final `+Inf`
/// bucket catches everything slower.
pub const LATENCY_BUCKET_BOUNDS_MS: [u64; 6] = [1, 5, 20, 50, 200, 1000];

/// Content type of the Prometheus text exposition format served at `GET /metrics`.
pub const PROMETHEUS_CONTENT_TYPE: &str = "text/plain; version=0.0.4; charset=utf-8";

/// Fixed-bucket, lock-free latency histogram in milliseconds.
///
/// Slot `i` counts observations in `(bound[i-1], bound[i]]` (Prometheus `le` is inclusive);
/// the last slot is the `+Inf` overflow. Rendering accumulates the slots into Prometheus'
/// cumulative buckets.
#[derive(Debug, Default)]
pub struct LatencyHistogram {
    buckets: [AtomicU64; LATENCY_BUCKET_BOUNDS_MS.len() + 1],
    sum_ms: AtomicU64,
    count: AtomicU64,
}

impl LatencyHistogram {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record one observation of `ms` milliseconds.
    pub fn observe_ms(&self, ms: u64) {
        let slot = LATENCY_BUCKET_BOUNDS_MS
            .iter()
            .position(|&bound| ms <= bound)
            .unwrap_or(LATENCY_BUCKET_BOUNDS_MS.len());
        if let Some(bucket) = self.buckets.get(slot) {
            bucket.fetch_add(1, Ordering::Relaxed);
        }
        self.sum_ms.fetch_add(ms, Ordering::Relaxed);
        self.count.fetch_add(1, Ordering::Relaxed);
    }

    /// Number of observations recorded.
    pub fn count(&self) -> u64 {
        self.count.load(Ordering::Relaxed)
    }

    /// Sum of all observed milliseconds.
    pub fn sum_ms(&self) -> u64 {
        self.sum_ms.load(Ordering::Relaxed)
    }

    /// Append this histogram to `out` in Prometheus text format.
    ///
    /// `_count` is emitted as the cumulative `+Inf` bucket, so the exposition invariant
    /// `le="+Inf" == _count` holds even while other threads are recording.
    pub fn render_prometheus(&self, out: &mut String, name: &str, help: &str) {
        // `fmt::Write` for `String` is infallible, so the discarded results can never be `Err`.
        let _ = writeln!(out, "# HELP {name} {help}");
        let _ = writeln!(out, "# TYPE {name} histogram");
        let mut cumulative: u64 = 0;
        for (slot, bucket) in self.buckets.iter().enumerate() {
            cumulative = cumulative.wrapping_add(bucket.load(Ordering::Relaxed));
            match LATENCY_BUCKET_BOUNDS_MS.get(slot) {
                Some(bound) => {
                    let _ = writeln!(out, "{name}_bucket{{le=\"{bound}\"}} {cumulative}");
                }
                None => {
                    let _ = writeln!(out, "{name}_bucket{{le=\"+Inf\"}} {cumulative}");
                }
            }
        }
        let _ = writeln!(out, "{name}_sum {}", self.sum_ms());
        let _ = writeln!(out, "{name}_count {cumulative}");
    }
}

/// Build the `GET /metrics` response: Prometheus text with its versioned content type.
pub fn prometheus_response(metrics: &ServerMetrics) -> Response {
    (
        [(header::CONTENT_TYPE, PROMETHEUS_CONTENT_TYPE)],
        metrics.render_prometheus(),
    )
        .into_response()
}

/// One agent's token bucket in fixed-point units: one token is `units_per_token` units and
/// each elapsed millisecond adds `refill_units_per_ms` units, so refill is exact integer math.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Bucket {
    units: u64,
    last_ms: u64,
}

/// Mutable limiter state guarded by the [`AgentRateLimiter`] mutex.
#[derive(Debug, Default)]
struct LimiterState {
    buckets: BTreeMap<String, Bucket>,
    next_sweep_ms: u64,
}

/// Per-agent token-bucket rate limiter with an injected clock (`now_ms`), so behaviour is
/// fully deterministic under test and replay.
///
/// Each agent gets `burst` tokens, refilled at `tokens_per_window` tokens every `window_ms`.
/// Idle buckets are evicted once they would have refilled to capacity; that eviction is
/// lossless (a returning agent gets a fresh, full bucket, exactly what it would have had), so
/// memory is bounded by the agents active within roughly two full-refill periods and 10,000
/// ephemeral agent ids cannot leak.
#[derive(Debug)]
pub struct AgentRateLimiter {
    capacity_units: u64,
    units_per_token: u64,
    refill_units_per_ms: u64,
    full_refill_ms: u64,
    state: Mutex<LimiterState>,
}

impl AgentRateLimiter {
    /// `burst` tokens of capacity, refilled at `tokens_per_window` tokens per `window_ms`.
    /// Zero arguments are clamped to 1 so a misconfiguration can never wedge the limiter shut.
    pub fn new(burst: u32, tokens_per_window: u32, window_ms: u64) -> Self {
        let units_per_token = window_ms.max(1);
        let refill_units_per_ms = u64::from(tokens_per_window.max(1));
        let capacity_units = u64::from(burst.max(1)).saturating_mul(units_per_token);
        Self {
            capacity_units,
            units_per_token,
            refill_units_per_ms,
            full_refill_ms: capacity_units.div_ceil(refill_units_per_ms),
            state: Mutex::new(LimiterState::default()),
        }
    }

    /// `rate_per_sec` sustained requests per second with bursts of up to `burst`.
    pub fn per_second(rate_per_sec: u32, burst: u32) -> Self {
        Self::new(burst, rate_per_sec, 1000)
    }

    /// Spend one token for `agent_id` at `now_ms`, or return `Err(retry_after_secs)`: the
    /// whole seconds (at least 1, rounded up) until the next token is available.
    pub fn check_allow(&self, agent_id: &str, now_ms: u64) -> Result<(), u64> {
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let state = &mut *guard;
        if now_ms >= state.next_sweep_ms {
            state
                .buckets
                .retain(|_, bucket| self.refilled_units(bucket, now_ms) < self.capacity_units);
            state.next_sweep_ms = now_ms.saturating_add(self.full_refill_ms);
        }
        if let Some(bucket) = state.buckets.get_mut(agent_id) {
            return self.take_token(bucket, now_ms);
        }
        let mut bucket = Bucket {
            units: self.capacity_units,
            last_ms: now_ms,
        };
        let verdict = self.take_token(&mut bucket, now_ms);
        state.buckets.insert(agent_id.to_owned(), bucket);
        verdict
    }

    /// Number of agents currently holding a bucket (for tests and diagnostics).
    pub fn tracked_agents(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .buckets
            .len()
    }

    /// Units `bucket` holds at `now_ms`; a clock that went backwards mints nothing.
    fn refilled_units(&self, bucket: &Bucket, now_ms: u64) -> u64 {
        let elapsed_ms = now_ms.saturating_sub(bucket.last_ms);
        bucket
            .units
            .saturating_add(elapsed_ms.saturating_mul(self.refill_units_per_ms))
            .min(self.capacity_units)
    }

    fn take_token(&self, bucket: &mut Bucket, now_ms: u64) -> Result<(), u64> {
        bucket.units = self.refilled_units(bucket, now_ms);
        bucket.last_ms = bucket.last_ms.max(now_ms);
        if let Some(rest) = bucket.units.checked_sub(self.units_per_token) {
            bucket.units = rest;
            return Ok(());
        }
        let deficit_units = self.units_per_token - bucket.units;
        let wait_ms = deficit_units.div_ceil(self.refill_units_per_ms);
        Err(wait_ms.div_ceil(1000).max(1))
    }
}

/// HTTP `429 Too Many Requests` with a `Retry-After` header (whole seconds, at least 1) and a
/// JSON error body.
pub fn rate_limit_response(retry_after_secs: u64) -> Response {
    let retry_after_secs = retry_after_secs.max(1);
    (
        StatusCode::TOO_MANY_REQUESTS,
        [(header::RETRY_AFTER, retry_after_secs.to_string())],
        Json(json!({
            "ok": false,
            "error": {
                "code": "rate_limited",
                "message": format!(
                    "agent exceeded its request budget; retry after {retry_after_secs}s"
                ),
                "retry_after_secs": retry_after_secs,
            },
        })),
    )
        .into_response()
}

/// Minimum spacing between two process samples, so scrape bursts cannot fork-storm `ps`.
pub const PROCESS_SAMPLE_MIN_INTERVAL_MS: u64 = 1_000;

/// Linux reports `/proc/<pid>/stat` CPU times in `USER_HZ` ticks, fixed at 100 by the ABI.
#[cfg(any(not(windows), test))]
const PROC_STAT_TICKS_PER_SEC: u64 = 100;

/// One reading of the server process tree's resident memory and cumulative CPU time.
///
/// `rss_bytes` stays the whole-tree total (server plus every live descendant), so the
/// `sace_process_rss_bytes` gauge keeps its meaning; the split fields explain where it goes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProcessSample {
    /// Resident set size of the server and all live descendants in bytes.
    pub rss_bytes: u64,
    /// User + system CPU time of the server and all live descendants in microseconds.
    pub cpu_micros: u64,
    /// Resident set size of the `sace-server` process alone in bytes.
    pub server_rss_bytes: u64,
    /// Summed resident set size of every live descendant (adapter) process in bytes.
    pub adapters_rss_bytes: u64,
    /// Number of live descendant processes found under the server.
    pub adapter_process_count: u64,
    /// Descendants grouped by readable process label, largest RSS first.
    pub adapter_groups: Vec<ProcessGroupUsage>,
}

/// Live descendant processes sharing one readable label (e.g. `node (adapters/ts)`).
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct ProcessGroupUsage {
    /// Readable label: binary basename, or `interpreter (adapters/<dir>)` for scripts.
    pub name: String,
    /// Live processes carrying this label.
    pub count: usize,
    /// Summed resident set size of those processes in bytes.
    pub rss_bytes: u64,
}

/// Distinct descendant labels reported before the smallest groups fold into `other`.
const MAX_PROCESS_GROUPS: usize = 24;

/// Interpreters whose readable label also names the adapter directory or script they run.
const INTERPRETER_NAMES: [&str; 10] = [
    "node", "nodejs", "bun", "deno", "python", "pypy", "ruby", "java", "php", "tsx",
];

/// Accumulates one process-tree walk: the server's own usage plus each live descendant.
struct ProcessTreeTotals {
    sample: ProcessSample,
    groups: BTreeMap<String, (usize, u64)>,
}

impl ProcessTreeTotals {
    fn new(server_rss_bytes: u64, server_cpu_micros: u64) -> Self {
        Self {
            sample: ProcessSample {
                rss_bytes: server_rss_bytes,
                cpu_micros: server_cpu_micros,
                server_rss_bytes,
                ..ProcessSample::default()
            },
            groups: BTreeMap::new(),
        }
    }

    fn add_descendant(&mut self, label: String, rss_bytes: u64, cpu_micros: u64) {
        let sample = &mut self.sample;
        sample.rss_bytes = sample.rss_bytes.saturating_add(rss_bytes);
        sample.cpu_micros = sample.cpu_micros.saturating_add(cpu_micros);
        sample.adapters_rss_bytes = sample.adapters_rss_bytes.saturating_add(rss_bytes);
        sample.adapter_process_count = sample.adapter_process_count.saturating_add(1);
        let (count, rss) = self.groups.entry(label).or_default();
        *count = count.saturating_add(1);
        *rss = rss.saturating_add(rss_bytes);
    }

    /// Groups sorted by RSS (then count, then name); past [`MAX_PROCESS_GROUPS`] the
    /// smallest fold into one `other` group so the status payload stays bounded.
    fn finish(self) -> ProcessSample {
        let by_rss = |left: &ProcessGroupUsage, right: &ProcessGroupUsage| {
            right
                .rss_bytes
                .cmp(&left.rss_bytes)
                .then_with(|| right.count.cmp(&left.count))
                .then_with(|| left.name.cmp(&right.name))
        };
        let mut groups: Vec<ProcessGroupUsage> = self
            .groups
            .into_iter()
            .map(|(name, (count, rss_bytes))| ProcessGroupUsage {
                name,
                count,
                rss_bytes,
            })
            .collect();
        groups.sort_by(by_rss);
        if groups.len() > MAX_PROCESS_GROUPS {
            let other = groups
                .split_off(MAX_PROCESS_GROUPS.saturating_sub(1))
                .into_iter()
                .fold(
                    ProcessGroupUsage {
                        name: "other".to_owned(),
                        ..ProcessGroupUsage::default()
                    },
                    |mut other, group| {
                        other.count = other.count.saturating_add(group.count);
                        other.rss_bytes = other.rss_bytes.saturating_add(group.rss_bytes);
                        other
                    },
                );
            groups.push(other);
            groups.sort_by(by_rss);
        }
        ProcessSample {
            adapter_groups: groups,
            ..self.sample
        }
    }
}

/// Readable group label for one process command line (`argv`): `sace-adapter-rs`,
/// `node (adapters/ts)`, `python3 (adapters/py)`, `python3 (worker.py)`, or the binary
/// basename for anything that is not a known interpreter.
fn process_group_label(args: &[&str]) -> String {
    let Some((program, rest)) = args.split_first() else {
        return "unknown".to_owned();
    };
    let exe = path_basename(program);
    if exe.is_empty() {
        return "unknown".to_owned();
    }
    let is_interpreter = INTERPRETER_NAMES.iter().any(|name| {
        exe.strip_prefix(name).is_some_and(|version| {
            version
                .bytes()
                .all(|byte| byte.is_ascii_digit() || byte == b'.')
        })
    });
    if !is_interpreter {
        return exe.to_owned();
    }
    if let Some(adapter) = rest.iter().find_map(|arg| adapter_dir(arg)) {
        return format!("{exe} (adapters/{adapter})");
    }
    match rest
        .iter()
        .find(|arg| !arg.starts_with('-'))
        .map(|script| path_basename(script))
    {
        Some(script) if !script.is_empty() => format!("{exe} ({script})"),
        _ => exe.to_owned(),
    }
}

/// File name of a path (either separator), without a Windows `.exe` suffix.
fn path_basename(path: &str) -> &str {
    let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
    name.strip_suffix(".exe").unwrap_or(name)
}

/// `<dir>` of the first `adapters/<dir>` path segment in one command-line argument.
fn adapter_dir(arg: &str) -> Option<&str> {
    let mut parts = arg.split(['/', '\\']);
    parts.find(|part| *part == "adapters")?;
    parts.next().filter(|dir| !dir.is_empty())
}

/// Group label of a live Linux process from `/proc/<pid>/cmdline`, falling back to the
/// `comm` field of its already-read `stat` line (kernel threads, zombies, hidden argv).
#[cfg(not(windows))]
fn proc_process_label(pid: u32, stat: &str) -> String {
    let cmdline = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
    let cmdline = String::from_utf8_lossy(&cmdline);
    let mut args: Vec<&str> = cmdline.split('\0').filter(|arg| !arg.is_empty()).collect();
    // A process that rewrote its title exposes one space-separated string.
    if args.len() == 1
        && let Some(single) = args.first().copied()
        && single.contains(' ')
    {
        args = single.split_whitespace().collect();
    }
    if args.is_empty() {
        return stat
            .split_once('(')
            .and_then(|(_, rest)| rest.rsplit_once(')'))
            .map_or_else(|| "unknown".to_owned(), |(comm, _)| comm.to_owned());
    }
    process_group_label(&args)
}

/// Sample server and descendant RSS, plus CPU time where available, without unsafe FFI.
pub fn sample_process() -> Option<ProcessSample> {
    #[cfg(windows)]
    {
        let (stdout, sampler_pid) = query_processes(&[])?;
        aggregate_process_rows(
            parse_windows_process_rows(&stdout),
            std::process::id(),
            sampler_pid,
            windows_process_label,
        )
    }
    #[cfg(not(windows))]
    {
        sample_from_procfs().or_else(|| {
            let (stdout, sampler_pid) = query_processes()?;
            aggregate_process_rows(
                stdout.lines().filter_map(parse_ps_line),
                std::process::id(),
                sampler_pid,
                |command| process_group_label(&command.split_whitespace().collect::<Vec<_>>()),
            )
        })
    }
}

#[cfg(not(windows))]
fn sample_from_procfs() -> Option<ProcessSample> {
    let root = std::process::id();
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let stat = std::fs::read_to_string("/proc/self/stat").ok()?;
    // Some Linux kernels omit task children. Fall back to ps in that case.
    std::fs::metadata(format!("/proc/self/task/{root}/children")).ok()?;
    let mut tree = ProcessTreeTotals::new(
        parse_proc_status_rss_bytes(&status)?,
        parse_proc_stat_cpu_micros(&stat)?,
    );
    let mut seen = std::collections::BTreeSet::from([root]);
    let mut pending = vec![root];
    while let Some(pid) = pending.pop() {
        // A child may be forked by any thread in the process.
        let Ok(tasks) = std::fs::read_dir(format!("/proc/{pid}/task")) else {
            continue;
        };
        for task in tasks.flatten() {
            let Ok(children) = std::fs::read_to_string(task.path().join("children")) else {
                continue;
            };
            for child in children.split_whitespace().filter_map(|id| id.parse().ok()) {
                if !seen.insert(child) {
                    continue;
                }
                // A child that exited since `children` was read is no longer live.
                let Ok(stat) = std::fs::read_to_string(format!("/proc/{child}/stat")) else {
                    continue;
                };
                let cpu_micros = parse_proc_stat_cpu_micros(&stat).unwrap_or(0);
                let rss_bytes = std::fs::read_to_string(format!("/proc/{child}/status"))
                    .ok()
                    .and_then(|status| parse_proc_status_rss_bytes(&status))
                    .unwrap_or(0);
                tree.add_descendant(proc_process_label(child, &stat), rss_bytes, cpu_micros);
                pending.push(child);
            }
        }
    }
    Some(tree.finish())
}

/// Read the native process listing and return the sampler PID for exclusion.
fn query_processes(#[cfg(windows)] pids: &[u32]) -> Option<(String, u32)> {
    #[cfg(windows)]
    {
        use std::process::{Command, Stdio};
        use std::time::Duration;

        let filter = pids
            .iter()
            .map(|pid| format!("ProcessId = {pid}"))
            .collect::<Vec<_>>()
            .join(" OR ");
        let filter = if filter.is_empty() {
            String::new()
        } else {
            format!(" -Filter '{filter}'")
        };
        let fields =
            "ProcessId,ParentProcessId,WorkingSetSize,CommandLine,KernelModeTime,UserModeTime";
        let script = format!(
            "$ErrorActionPreference = 'Stop'; \
             [Console]::OutputEncoding = [System.Text.Encoding]::UTF8; \
             Get-CimInstance -ClassName Win32_Process{filter} -Property {fields} | \
             Select-Object {fields} | \
             ConvertTo-Json -Compress"
        );
        let mut command = sace_host::command("powershell.exe");
        command
            .args(["-NoProfile", "-NonInteractive", "-Command", &script])
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut child = sace_host::spawn_in_group(&mut command).ok()?;
        let sampler_pid = child.id();
        let stdout = child.stdout.take()?;
        // Drain the pipe concurrently so a large process listing cannot block PowerShell.
        let reader = std::thread::Builder::new().spawn(move || std::io::read_to_string(stdout));
        // CIM can take several seconds to enumerate a busy Windows host. The narrower
        // adapter-residency lookup only asks about a handful of known processes.
        let timeout = Duration::from_secs(if pids.is_empty() { 20 } else { 3 });
        let exit = sace_host::wait_bounded(&mut child, timeout).ok()?;
        if !exit.success() {
            return None;
        }
        let output = reader.ok()?.join().ok()?.ok()?;
        Some((output, sampler_pid))
    }
    #[cfg(not(windows))]
    {
        let mut command = sace_host::command("ps");
        command.arg("-A");
        if cfg!(target_os = "linux") {
            command.arg("--cumulative");
        } else if !cfg!(target_os = "macos") {
            command.arg("-S");
        }
        // macOS ps can report live descendants, but its CPU column omits reaped children.
        // `-ww` keeps the trailing command column untruncated for the group labels.
        let child = command
            .args(["-ww", "-o", "pid=,ppid=,rss=,cputime=,command="])
            .env("LC_ALL", "C")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
            .ok()?;
        let sampler_pid = child.id();
        let output = child.wait_with_output().ok()?;
        if !output.status.success() {
            return None;
        }
        Some((
            String::from_utf8_lossy(&output.stdout).into_owned(),
            sampler_pid,
        ))
    }
}

/// One process from a host process listing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ProcessRow<T> {
    pid: u32,
    parent: u32,
    rss_bytes: u64,
    cpu_micros: u64,
    command: T,
}

/// Roll up the server and live descendants, excluding the sampler and its subtree.
fn aggregate_process_rows<T: AsRef<str>>(
    rows: impl IntoIterator<Item = ProcessRow<T>>,
    root: u32,
    skip_pid: u32,
    label: impl Fn(&str) -> String,
) -> Option<ProcessSample> {
    let mut root_usage = None;
    let mut children: BTreeMap<u32, Vec<ProcessRow<T>>> = BTreeMap::new();
    for row in rows {
        if row.pid == skip_pid {
            continue;
        }
        if row.pid == root {
            root_usage = Some((row.rss_bytes, row.cpu_micros));
        } else {
            children.entry(row.parent).or_default().push(row);
        }
    }
    let (rss_bytes, cpu_micros) = root_usage?;
    let mut tree = ProcessTreeTotals::new(rss_bytes, cpu_micros);
    let mut pending = vec![root];
    while let Some(pid) = pending.pop() {
        for row in children.remove(&pid).into_iter().flatten() {
            tree.add_descendant(label(row.command.as_ref()), row.rss_bytes, row.cpu_micros);
            pending.push(row.pid);
        }
    }
    Some(tree.finish())
}

/// Parse one `ps -o pid=,ppid=,rss=,cputime=,command=` row; the command may contain spaces.
#[cfg(any(not(windows), test))]
fn parse_ps_line(line: &str) -> Option<ProcessRow<&str>> {
    fn split_field(field: &str) -> Option<(&str, &str)> {
        let field = field.trim_start();
        let end = field.find(char::is_whitespace).unwrap_or(field.len());
        (end > 0).then(|| field.split_at(end))
    }

    let (pid, rest) = split_field(line)?;
    let (parent, rest) = split_field(rest)?;
    let (rss_kib, rest) = split_field(rest)?;
    let (cputime, command) = split_field(rest)?;
    let rss_kib = rss_kib.parse::<u64>().ok()?;
    Some(ProcessRow {
        pid: pid.parse().ok()?,
        parent: parent.parse().ok()?,
        rss_bytes: rss_kib.checked_mul(1024)?,
        cpu_micros: parse_cputime_micros(cputime)?,
        command: command.trim(),
    })
}

/// Preserve quoted paths containing spaces. The shared labeler accepts backslashes.
#[cfg(any(windows, test))]
fn windows_process_label(command: &str) -> String {
    let mut args = Vec::new();
    for (index, part) in command.split('"').enumerate() {
        if index % 2 == 0 {
            args.extend(part.split_whitespace());
        } else if !part.is_empty() {
            args.push(part);
        }
    }
    process_group_label(&args)
}

/// Resident bytes of the given direct sidecar processes. Vanished processes contribute zero.
pub(crate) fn adapter_rss_bytes(pids: &[u32]) -> u64 {
    #[cfg(target_os = "linux")]
    {
        pids.iter()
            .filter_map(|pid| std::fs::read_to_string(format!("/proc/{pid}/status")).ok())
            .filter_map(|status| parse_proc_status_rss_bytes(&status))
            .sum()
    }
    #[cfg(windows)]
    {
        if pids.is_empty() {
            return 0;
        }
        query_processes(pids).map_or(0, |(stdout, _)| {
            parse_windows_process_rows(&stdout)
                .into_iter()
                .filter(|row| pids.contains(&row.pid))
                .fold(0_u64, |total, row| total.saturating_add(row.rss_bytes))
        })
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        if pids.is_empty() {
            return 0;
        }
        let ids = pids
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(",");
        sace_host::command("ps")
            .args(["-o", "rss=", "-p", &ids])
            .output()
            .ok()
            .map_or(0, |output| {
                String::from_utf8_lossy(&output.stdout)
                    .split_whitespace()
                    .filter_map(|rss| rss.parse::<u64>().ok())
                    .sum::<u64>()
                    .saturating_mul(1024)
            })
    }
}

/// `VmRSS:  1234 kB` from `/proc/self/status`, in bytes. Read instead of `statm` resident
/// pages because std has no safe page-size query, and pages are 16 or 64 KiB on some kernels.
#[cfg(any(not(windows), test))]
fn parse_proc_status_rss_bytes(status: &str) -> Option<u64> {
    let line = status.lines().find_map(|l| l.strip_prefix("VmRSS:"))?;
    let mut parts = line.split_whitespace();
    let kib: u64 = parts.next()?.parse().ok()?;
    match parts.next() {
        Some("kB") | None => kib.checked_mul(1024),
        Some(_) => None,
    }
}

/// CPU ticks for the process and its waited-for children (fields 14 through 17).
/// Count fields after the last `)` because `comm` may contain parentheses.
#[cfg(any(not(windows), test))]
fn parse_proc_stat_cpu_micros(stat: &str) -> Option<u64> {
    let (_, after_comm) = stat.rsplit_once(')')?;
    let mut fields = after_comm.split_whitespace().skip(11);
    let ticks = (0..4).try_fold(0_u64, |total, _| {
        total.checked_add(fields.next()?.parse().ok()?)
    })?;
    ticks.checked_mul(1_000_000 / PROC_STAT_TICKS_PER_SEC)
}

/// ConvertTo-Json emits a bare object when the process query has exactly one result.
#[cfg(any(windows, test))]
fn parse_windows_process_rows(stdout: &str) -> Vec<ProcessRow<String>> {
    use serde_json::Value;

    let Ok(document) = serde_json::from_str::<Value>(stdout.trim_start_matches('\u{feff}')) else {
        return Vec::new();
    };
    let rows = match &document {
        Value::Array(rows) => rows.as_slice(),
        Value::Object(_) => std::slice::from_ref(&document),
        _ => return Vec::new(),
    };
    rows.iter()
        .filter_map(|row| {
            let pid = u32::try_from(row.get("ProcessId")?.as_u64()?).ok()?;
            let parent = u32::try_from(row.get("ParentProcessId")?.as_u64()?).ok()?;
            let unsigned = |field: &str| {
                row.get(field)
                    .and_then(|value| value.as_u64().or_else(|| value.as_str()?.parse().ok()))
                    .unwrap_or_default()
            };
            let rss_bytes = unsigned("WorkingSetSize");
            let kernel_ticks = u128::from(unsigned("KernelModeTime"));
            let user_ticks = u128::from(unsigned("UserModeTime"));
            // Divide the sum of the 100 ns ticks before narrowing to preserve precision.
            let cpu_micros = u64::try_from((kernel_ticks + user_ticks) / 10).ok()?;
            let command = row
                .get("CommandLine")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            Some(ProcessRow {
                pid,
                parent,
                rss_bytes,
                cpu_micros,
                command,
            })
        })
        .collect()
}

/// `[DD-][[HH:]MM:]SS[.frac]` to microseconds. macOS lets minutes run past 59 (`125:07.50`);
/// Linux procps prints `[DD-]HH:MM:SS`. Fractions beyond microseconds are truncated.
#[cfg(any(not(windows), test))]
fn parse_cputime_micros(text: &str) -> Option<u64> {
    let (days, clock) = match text.split_once('-') {
        Some((days, clock)) => (days.parse::<u64>().ok()?, clock),
        None => (0, text),
    };
    let (whole, frac) = clock.split_once('.').unwrap_or((clock, ""));
    let mut secs: u64 = 0;
    for part in whole.split(':') {
        secs = secs.checked_mul(60)?.checked_add(part.parse().ok()?)?;
    }
    if !frac.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let frac = frac.get(..6).unwrap_or(frac);
    let mut frac_micros: u64 = if frac.is_empty() {
        0
    } else {
        frac.parse().ok()?
    };
    for _ in frac.len()..6 {
        frac_micros *= 10;
    }
    days.checked_mul(86_400)?
        .checked_add(secs)?
        .checked_mul(1_000_000)?
        .checked_add(frac_micros)
}

#[cfg(test)]
mod tests {
    use super::{
        AgentRateLimiter, LatencyHistogram, MAX_PROCESS_GROUPS, PROMETHEUS_CONTENT_TYPE,
        ProcessGroupUsage, ProcessRow, ProcessTreeTotals, ServerMetrics, aggregate_process_rows,
        parse_cputime_micros, parse_proc_stat_cpu_micros, parse_proc_status_rss_bytes,
        parse_ps_line, parse_windows_process_rows, process_group_label, prometheus_response,
        rate_limit_response, windows_process_label,
    };
    use axum::http::{StatusCode, header};
    use http_body_util::BodyExt;
    use std::collections::BTreeMap;

    #[test]
    fn burst_is_spent_then_rejected_with_exact_retry_after() {
        // Burst 3, one token every 10 s.
        let limiter = AgentRateLimiter::new(3, 1, 10_000);
        for _ in 0..3 {
            assert_eq!(limiter.check_allow("a", 0), Ok(()));
        }
        assert_eq!(limiter.check_allow("a", 0), Err(10));
        assert_eq!(limiter.check_allow("a", 2_500), Err(8)); // 7.5 s left, rounded up
        assert_eq!(limiter.check_allow("a", 9_999), Err(1)); // 1 ms left still means 1 s
        assert_eq!(limiter.check_allow("a", 10_000), Ok(()));
        assert_eq!(limiter.check_allow("a", 10_000), Err(10));
    }

    #[test]
    fn refill_is_exact_and_capped_at_burst() {
        // 4 tokens/s (one per 250 ms), burst 2.
        let limiter = AgentRateLimiter::per_second(4, 2);
        assert_eq!(limiter.check_allow("a", 1_000), Ok(()));
        assert_eq!(limiter.check_allow("a", 1_000), Ok(()));
        assert_eq!(limiter.check_allow("a", 1_000), Err(1));
        assert_eq!(limiter.check_allow("a", 1_249), Err(1));
        assert_eq!(limiter.check_allow("a", 1_250), Ok(()));
        assert_eq!(limiter.check_allow("a", 1_250), Err(1));
        // A long idle period refills to the burst and never beyond it.
        assert_eq!(limiter.check_allow("a", 60_000), Ok(()));
        assert_eq!(limiter.check_allow("a", 60_000), Ok(()));
        assert_eq!(limiter.check_allow("a", 60_000), Err(1));
    }

    #[test]
    fn agents_are_isolated() {
        let limiter = AgentRateLimiter::new(1, 1, 1_000);
        assert_eq!(limiter.check_allow("a", 0), Ok(()));
        assert_eq!(limiter.check_allow("a", 0), Err(1));
        assert_eq!(limiter.check_allow("b", 0), Ok(()));
        assert_eq!(limiter.check_allow("b", 0), Err(1));
        assert_eq!(limiter.check_allow("a", 999), Err(1));
        assert_eq!(limiter.tracked_agents(), 2);
    }

    #[test]
    fn clock_going_backwards_never_mints_tokens() {
        let limiter = AgentRateLimiter::new(1, 1, 1_000);
        assert_eq!(limiter.check_allow("a", 5_000), Ok(()));
        assert_eq!(limiter.check_allow("a", 4_000), Err(1));
        assert_eq!(limiter.check_allow("a", 5_999), Err(1));
        assert_eq!(limiter.check_allow("a", 6_000), Ok(()));
    }

    #[test]
    fn idle_buckets_are_evicted_so_ephemeral_agents_do_not_leak() {
        // 10 tokens/s, burst 5: an empty-ish bucket is full again after 500 ms.
        let limiter = AgentRateLimiter::per_second(10, 5);
        for i in 0..10_000 {
            assert_eq!(limiter.check_allow(&format!("ephemeral-{i}"), 0), Ok(()));
        }
        for _ in 0..5 {
            assert_eq!(limiter.check_allow("hot", 400), Ok(()));
        }
        assert_eq!(limiter.check_allow("hot", 400), Err(1));
        assert_eq!(limiter.tracked_agents(), 10_001);

        // The sweep at 500 ms drops every bucket that has refilled to capacity, keeps "hot".
        assert_eq!(limiter.check_allow("survivor", 500), Ok(()));
        assert_eq!(limiter.tracked_agents(), 2);

        // "hot" kept its partially drained state: 100 ms * 10/s = exactly one token.
        assert_eq!(limiter.check_allow("hot", 500), Ok(()));
        assert_eq!(limiter.check_allow("hot", 500), Err(1));

        // Eviction is lossless: a returning ephemeral agent has its full burst.
        for _ in 0..5 {
            assert_eq!(limiter.check_allow("ephemeral-0", 500), Ok(()));
        }
        assert_eq!(limiter.check_allow("ephemeral-0", 500), Err(1));
    }

    #[test]
    fn zero_configuration_is_clamped_instead_of_wedging_shut() {
        let limiter = AgentRateLimiter::new(0, 0, 0);
        assert_eq!(limiter.check_allow("a", 0), Ok(()));
        assert_eq!(limiter.check_allow("a", 0), Err(1));
        assert_eq!(limiter.check_allow("a", 1), Ok(()));
    }

    #[test]
    fn histogram_buckets_are_cumulative_and_le_inclusive() {
        let histogram = LatencyHistogram::new();
        for ms in [0, 1, 2, 5, 50, 999, 1_000, 1_001, 60_000] {
            histogram.observe_ms(ms);
        }
        assert_eq!(histogram.count(), 9);
        assert_eq!(histogram.sum_ms(), 63_058);
        let mut out = String::new();
        histogram.render_prometheus(&mut out, "x_ms", "Test latency.");
        let expected = "# HELP x_ms Test latency.\n\
                        # TYPE x_ms histogram\n\
                        x_ms_bucket{le=\"1\"} 2\n\
                        x_ms_bucket{le=\"5\"} 4\n\
                        x_ms_bucket{le=\"20\"} 4\n\
                        x_ms_bucket{le=\"50\"} 5\n\
                        x_ms_bucket{le=\"200\"} 5\n\
                        x_ms_bucket{le=\"1000\"} 7\n\
                        x_ms_bucket{le=\"+Inf\"} 9\n\
                        x_ms_sum 63058\n\
                        x_ms_count 9\n";
        assert_eq!(out, expected);
    }

    #[test]
    fn histogram_is_lock_free_and_loses_no_samples_under_contention() {
        let histogram = LatencyHistogram::new();
        std::thread::scope(|scope| {
            for t in 0..8_u64 {
                let histogram = &histogram;
                scope.spawn(move || {
                    for i in 0..1_000_u64 {
                        histogram.observe_ms((t * 1_000 + i) % 1_500);
                    }
                });
            }
        });
        assert_eq!(histogram.count(), 8_000);
        let mut out = String::new();
        histogram.render_prometheus(&mut out, "y_ms", "Contended.");
        assert!(out.contains("y_ms_bucket{le=\"+Inf\"} 8000\n"));
        assert!(out.contains("y_ms_count 8000\n"));
    }

    #[test]
    fn gauges_move_both_ways_and_saturate_at_zero() {
        let metrics = ServerMetrics::new();
        ServerMetrics::inc(&metrics.active_txs_gauge);
        ServerMetrics::inc(&metrics.active_txs_gauge);
        ServerMetrics::dec(&metrics.active_txs_gauge);
        ServerMetrics::dec(&metrics.sse_subscribers_gauge);
        ServerMetrics::set(&metrics.compiler_queue_depth_gauge, 7);
        let text = metrics.render_prometheus();
        let lines: Vec<&str> = text.lines().collect();
        assert!(lines.contains(&"sace_active_txs 1"));
        assert!(lines.contains(&"sace_sse_subscribers 0"));
        assert!(lines.contains(&"sace_compiler_queue_depth 7"));
    }

    #[test]
    fn prometheus_exposition_is_well_formed() {
        let metrics = ServerMetrics::new();
        for _ in 0..3 {
            ServerMetrics::inc(&metrics.requests_total);
        }
        ServerMetrics::inc(&metrics.rate_limited_total);
        metrics.read_duration_ms.observe_ms(3);
        metrics.commit_duration_ms.observe_ms(250);
        let text = metrics.render_prometheus();
        assert!(text.ends_with('\n'));
        let lines: Vec<&str> = text.lines().collect();
        for expected in [
            "# TYPE sace_requests_total counter",
            "sace_requests_total 3",
            "sace_rate_limited_total 1",
            "sace_commits_failed_total 0",
            "# TYPE sace_active_txs gauge",
            "# TYPE sace_read_duration_ms histogram",
            "sace_read_duration_ms_bucket{le=\"1\"} 0",
            "sace_read_duration_ms_bucket{le=\"5\"} 1",
            "sace_read_duration_ms_bucket{le=\"+Inf\"} 1",
            "sace_read_duration_ms_sum 3",
            "sace_read_duration_ms_count 1",
            "# TYPE sace_commit_duration_ms histogram",
            "sace_commit_duration_ms_bucket{le=\"200\"} 0",
            "sace_commit_duration_ms_bucket{le=\"1000\"} 1",
            "sace_commit_duration_ms_sum 250",
            "sace_commit_duration_ms_count 1",
        ] {
            assert!(
                lines.contains(&expected),
                "missing line {expected:?} in:\n{text}"
            );
        }

        // Structure: each family has exactly one `# TYPE`, declared before its samples, and
        // every sample is `<family>[_bucket|_sum|_count][{labels}] <u64>`.
        let mut families: BTreeMap<&str, &str> = BTreeMap::new();
        for line in &lines {
            if let Some(decl) = line.strip_prefix("# TYPE ") {
                let (name, kind) = decl.split_once(' ').expect("TYPE has a kind");
                assert!(matches!(kind, "counter" | "gauge" | "histogram"));
                assert!(
                    families.insert(name, kind).is_none(),
                    "duplicate TYPE {name}"
                );
                continue;
            }
            if line.starts_with("# HELP ") {
                continue;
            }
            let (series, value) = line.rsplit_once(' ').expect("sample has a value");
            value.parse::<f64>().expect("sample value is a number");
            let name = series.split('{').next().expect("series has a name");
            let family = ["_bucket", "_sum", "_count"]
                .iter()
                .find_map(|suffix| {
                    name.strip_suffix(suffix)
                        .filter(|base| families.get(base) == Some(&"histogram"))
                })
                .unwrap_or(name);
            assert!(
                families.contains_key(family),
                "sample {line:?} precedes its TYPE"
            );
        }
        assert_eq!(families.len(), 16);
    }

    fn aggregate_ps_output(stdout: &str, root: u32, skip_pid: u32) -> Option<super::ProcessSample> {
        aggregate_process_rows(
            stdout.lines().filter_map(parse_ps_line),
            root,
            skip_pid,
            |command| process_group_label(&command.split_whitespace().collect::<Vec<_>>()),
        )
    }

    #[test]
    fn ps_output_parses_macos_and_linux_cputime_forms() {
        assert_eq!(
            parse_ps_line("4242 1 13856 0:00.08 node").map(|row| (row.rss_bytes, row.cpu_micros)),
            Some((13_856 * 1024, 80_000))
        );
        // macOS lets minutes run past 59; Linux procps prints `[DD-]HH:MM:SS`.
        assert_eq!(parse_cputime_micros("125:07.50"), Some(7_507_500_000));
        assert_eq!(parse_cputime_micros("01:02:03"), Some(3_723_000_000));
        assert_eq!(parse_cputime_micros("1-02:03:04"), Some(93_784_000_000));
        assert_eq!(parse_cputime_micros("0:01.1234567"), Some(1_123_456));
        for bad in ["", "1::2", "0:0x", "0:01.5e", "-1:00"] {
            assert_eq!(parse_cputime_micros(bad), None, "{bad:?}");
        }
        assert_eq!(parse_ps_line("7 1  0:00.01"), None);
        assert_eq!(parse_ps_line("7 1 abc 0:00.01"), None);
        assert_eq!(parse_ps_line("7 1 1024 invalid"), None);
        assert_eq!(
            parse_ps_line("  4242     1  13856   0:00.08 /usr/bin/node /r/adapters/ts/a b.js"),
            Some(ProcessRow {
                pid: 4242,
                parent: 1,
                rss_bytes: 13_856 * 1024,
                cpu_micros: 80_000,
                command: "/usr/bin/node /r/adapters/ts/a b.js",
            })
        );
        // The command column is optional (e.g. a zombie with no argv).
        assert_eq!(
            parse_ps_line("7 1 0 0:00.00").map(|row| row.command),
            Some("")
        );
        assert_eq!(parse_ps_line("7 1 0"), None);
        assert_eq!(parse_ps_line("x 1 0 0:00.00 cmd"), None);
    }

    #[test]
    fn process_group_labels_name_adapters_interpreters_and_binaries() {
        let label = |cmd: &str| process_group_label(&cmd.split_whitespace().collect::<Vec<_>>());
        assert_eq!(
            label("/repo/target/release/sace-adapter-rs --stdio"),
            "sace-adapter-rs"
        );
        assert_eq!(
            label("/usr/bin/node /repo/adapters/ts/dist/main.js --stdio"),
            "node (adapters/ts)"
        );
        assert_eq!(
            label("node --enable-source-maps adapters/sfc/dist/index.js"),
            "node (adapters/sfc)"
        );
        assert_eq!(
            label("/opt/homebrew/bin/node /x/adapters/quint/bin/run.mjs"),
            "node (adapters/quint)"
        );
        assert_eq!(
            label("/usr/bin/python3 -u /repo/adapters/py/sace_adapter.py"),
            "python3 (adapters/py)"
        );
        assert_eq!(
            label(r"C:\tools\node.exe C:\repo\adapters\ts\main.js"),
            "node (adapters/ts)"
        );
        assert_eq!(
            label("python3.12 tools/worker.py"),
            "python3.12 (worker.py)"
        );
        assert_eq!(label("node"), "node");
        assert_eq!(label("/usr/local/bin/gopls serve"), "gopls");
        // `nodemon` is not the `node` interpreter, so it keeps its own basename.
        assert_eq!(label("/usr/bin/nodemon adapters/ts/x.js"), "nodemon");
        assert_eq!(process_group_label(&[]), "unknown");
        assert_eq!(process_group_label(&["/"]), "unknown");
    }

    #[test]
    fn ps_rows_split_server_rss_from_grouped_adapter_descendants() {
        let ps = "  100     1  51200   0:01.00 /usr/local/bin/sace-server serve
  200   100  10240   0:00.50 /repo/target/release/sace-adapter-rs
  201   100  20480   0:00.25 node /repo/adapters/ts/dist/main.js
  202   100  30720   0:00.25 node /repo/adapters/ts/dist/main.js
  300   202   4096   0:00.10 /usr/bin/python3 /repo/adapters/py/main.py
  400     1  99999   0:09.00 /usr/bin/unrelated
  500   100   1024   0:00.00 ps -A
";
        let sample = aggregate_ps_output(ps, 100, 500).expect("root row present");
        assert_eq!(sample.server_rss_bytes, 51_200 * 1024);
        assert_eq!(
            sample.adapters_rss_bytes,
            (10_240 + 20_480 + 30_720 + 4_096) * 1024
        );
        assert_eq!(
            sample.rss_bytes,
            sample.server_rss_bytes + sample.adapters_rss_bytes,
            "the legacy total stays server + descendants"
        );
        assert_eq!(sample.adapter_process_count, 4);
        assert_eq!(sample.cpu_micros, 2_100_000);
        assert_eq!(
            sample.adapter_groups,
            vec![
                ProcessGroupUsage {
                    name: "node (adapters/ts)".to_owned(),
                    count: 2,
                    rss_bytes: 51_200 * 1024,
                },
                ProcessGroupUsage {
                    name: "sace-adapter-rs".to_owned(),
                    count: 1,
                    rss_bytes: 10_240 * 1024,
                },
                ProcessGroupUsage {
                    name: "python3 (adapters/py)".to_owned(),
                    count: 1,
                    rss_bytes: 4_096 * 1024,
                },
            ]
        );
        assert_eq!(aggregate_ps_output(ps, 999, 500), None, "root row missing");

        // A server without descendants reports its own RSS as the whole total.
        let alone = aggregate_ps_output("  100 1 2048 0:00.01 sace-server\n", 100, 1)
            .expect("root row present");
        assert_eq!(alone.rss_bytes, 2_048 * 1024);
        assert_eq!(alone.server_rss_bytes, 2_048 * 1024);
        assert_eq!(alone.adapters_rss_bytes, 0);
        assert_eq!(alone.adapter_process_count, 0);
        assert!(alone.adapter_groups.is_empty());
    }

    #[test]
    fn windows_process_listing_accepts_one_object_or_an_array() {
        let row = r#"{"ProcessId":100,"ParentProcessId":1,"WorkingSetSize":"8193","CommandLine":"sace.exe"}"#;
        let sample = |output: &str| {
            aggregate_process_rows(
                parse_windows_process_rows(output),
                100,
                500,
                windows_process_label,
            )
        };
        let single = sample(row).expect("the server row is present");
        assert_eq!(single.server_rss_bytes, 8193);
        assert_eq!(single.rss_bytes, 8193);
        assert_eq!(single.adapters_rss_bytes, 0);
        assert_eq!(sample(&format!("[{row}]")), Some(single.clone()));
        assert_eq!(sample(&format!("\u{feff}{row}")), Some(single));
    }

    #[test]
    fn windows_process_listing_converts_cpu_ticks_without_overflow() {
        let rows = parse_windows_process_rows(
            r#"[
              {"ProcessId":1,"ParentProcessId":0,"KernelModeTime":11,"UserModeTime":"29"},
              {"ProcessId":2,"ParentProcessId":1,"KernelModeTime":null,"UserModeTime":"102"},
              {"ProcessId":3,"ParentProcessId":1,"KernelModeTime":"18446744073709551615",
               "UserModeTime":18446744073709551615},
              {"ProcessId":4,"ParentProcessId":1,"UserModeTime":"invalid"}
            ]"#,
        );
        let micros: Vec<u64> = rows.iter().map(|row| row.cpu_micros).collect();
        assert_eq!(micros, [4, 10, 3_689_348_814_741_910_323, 0]);
    }

    #[cfg(windows)]
    #[test]
    fn live_windows_sample_reports_rss_and_accumulates_cpu_time() {
        use std::sync::atomic::Ordering;
        use std::time::Duration;
        use tokio::time::Instant;

        let metrics = ServerMetrics::new();
        assert!(metrics.refresh_process_sample(10_000));
        assert!(metrics.server_rss_bytes_gauge.load(Ordering::Relaxed) > 0);
        let before = metrics.process_cpu_micros_total.load(Ordering::Relaxed);
        let started = Instant::now();
        let mut n = 1_u64;
        while started.elapsed() < Duration::from_millis(250) {
            for _ in 0..1_000 {
                n = std::hint::black_box(n.wrapping_mul(3));
            }
        }
        assert!(metrics.refresh_process_sample(11_000));
        assert!(metrics.process_cpu_micros_total.load(Ordering::Relaxed) > before);
    }

    #[test]
    fn process_refresh_does_not_start_a_second_sample_while_one_is_running() {
        let metrics = ServerMetrics::new();
        let mut running = metrics.process_sampled_at_ms.lock().unwrap();
        *running = Some(10_000);
        assert!(!metrics.refresh_process_sample(20_000));
    }

    #[test]
    fn windows_process_listing_counts_only_descendants_and_groups_quoted_paths() {
        let json = r#"[
          {"ProcessId":301,"ParentProcessId":300,"WorkingSetSize":2048,"CommandLine":{}},
          {"ProcessId":100,"ParentProcessId":1,"WorkingSetSize":8192,"CommandLine":"sace.exe"},
          {"ProcessId":200,"ParentProcessId":100,"WorkingSetSize":4096,
           "CommandLine":"\"C:\\Program Files\\nodejs\\node.exe\" \"C:\\My Repo\\adapters\\ts\\dist\\index.js\""},
          {"ProcessId":201,"ParentProcessId":100,"WorkingSetSize":4096,
           "CommandLine":"node.exe C:\\repo\\adapters\\ts\\dist\\index.js"},
          {"ProcessId":300,"ParentProcessId":201,"WorkingSetSize":null,"CommandLine":null},
          {"ProcessId":400,"ParentProcessId":1,"WorkingSetSize":65536,"CommandLine":"unrelated.exe"},
          {"ProcessId":500,"ParentProcessId":100,"WorkingSetSize":65536,"CommandLine":"powershell.exe"},
          {"ProcessId":501,"ParentProcessId":500,"WorkingSetSize":65536,"CommandLine":"child.exe"},
          {"ProcessId":"invalid","ParentProcessId":100,"WorkingSetSize":65536,"CommandLine":"invalid.exe"}
        ]"#;
        let sample = aggregate_process_rows(
            parse_windows_process_rows(json),
            100,
            500,
            windows_process_label,
        )
        .expect("the server row is present");
        assert_eq!(sample.server_rss_bytes, 8192);
        assert_eq!(sample.rss_bytes, 18_432);
        assert_eq!(sample.adapters_rss_bytes, 10_240);
        assert_eq!(sample.adapter_process_count, 4);
        assert_eq!(
            sample.adapter_groups,
            [
                ProcessGroupUsage {
                    name: "node (adapters/ts)".to_owned(),
                    count: 2,
                    rss_bytes: 8192,
                },
                ProcessGroupUsage {
                    name: "unknown".to_owned(),
                    count: 2,
                    rss_bytes: 2048,
                },
            ]
        );
    }

    #[test]
    fn windows_process_listing_fails_cleanly_for_empty_or_invalid_output() {
        for output in [
            "",
            "[]",
            "null",
            "not JSON",
            r#"{"ProcessId":200,"ParentProcessId":1}"#,
        ] {
            assert_eq!(
                aggregate_process_rows(
                    parse_windows_process_rows(output),
                    100,
                    500,
                    windows_process_label,
                ),
                None,
                "{output:?}"
            );
        }
    }

    #[test]
    fn process_groups_are_bounded_with_an_other_bucket() {
        let mut tree = ProcessTreeTotals::new(1_000, 0);
        for i in 0..(MAX_PROCESS_GROUPS as u64 + 10) {
            tree.add_descendant(format!("bin-{i:02}"), 100 + i, 0);
        }
        let sample = tree.finish();
        assert_eq!(sample.adapter_groups.len(), MAX_PROCESS_GROUPS);
        assert_eq!(sample.adapter_process_count, MAX_PROCESS_GROUPS as u64 + 10);
        let other = sample
            .adapter_groups
            .iter()
            .find(|group| group.name == "other")
            .expect("tail folded into other");
        assert_eq!(other.count, 11);
        let total: u64 = sample.adapter_groups.iter().map(|g| g.rss_bytes).sum();
        assert_eq!(total, sample.adapters_rss_bytes);
        assert!(
            sample
                .adapter_groups
                .windows(2)
                .all(|pair| pair[0].rss_bytes >= pair[1].rss_bytes),
            "groups stay sorted by RSS desc"
        );
    }

    #[test]
    fn procfs_rss_and_cpu_parse_without_page_size_or_unsafe() {
        let status = "Name:\tsace-server\nVmPeak:\t  99999 kB\nVmRSS:\t   20480 kB\nThreads:\t9\n";
        assert_eq!(parse_proc_status_rss_bytes(status), Some(20_480 * 1024));
        assert_eq!(parse_proc_status_rss_bytes("Name:\tx\n"), None);
        // Include the CPU time of children that have already exited and been waited for.
        let stat = "4242 (sace (srv) x) S 1 4242 4242 0 -1 4194560 100 0 0 0 250 50 75 25 20 0 9 0";
        assert_eq!(parse_proc_stat_cpu_micros(stat), Some(4_000_000));
        assert_eq!(parse_proc_stat_cpu_micros("4242 (x) S 1 2"), None);
    }

    // Exercise the Unix sampler with a live `sleep` child.
    #[cfg(unix)]
    #[test]
    fn live_process_rss_and_cpu_are_exported_and_refreshes_are_time_gated() {
        let metrics = ServerMetrics::new();
        // A live child must show up as a descendant, separate from the server's own RSS.
        let mut child = sace_host::command("sleep")
            .arg("30")
            .spawn()
            .expect("spawn sleep");
        assert!(
            metrics.refresh_process_sample(10_000),
            "first sample is taken"
        );
        let _ = child.kill();
        let _ = child.wait();
        let load =
            |gauge: &std::sync::atomic::AtomicU64| gauge.load(std::sync::atomic::Ordering::Relaxed);
        let server = load(&metrics.server_rss_bytes_gauge);
        let adapters = load(&metrics.adapters_rss_bytes_gauge);
        assert!(server > 1_000_000, "server's own RSS is positive: {server}");
        assert_eq!(
            load(&metrics.process_rss_bytes_gauge),
            server + adapters,
            "the total RSS is exactly server + descendants"
        );
        assert!(load(&metrics.adapter_process_count_gauge) >= 1);
        let groups = metrics.adapter_groups();
        assert!(
            groups.iter().any(|group| group.name == "sleep"),
            "the sleep child is labelled by basename: {groups:?}"
        );
        assert!(!metrics.refresh_process_sample(10_500), "gated within 1 s");
        assert!(
            metrics.refresh_process_sample(11_000),
            "due again after 1 s"
        );
        let text = metrics.render_prometheus();
        let lines: Vec<&str> = text.lines().collect();
        assert!(lines.contains(&"# TYPE sace_process_rss_bytes gauge"));
        assert!(lines.contains(&"# TYPE sace_process_cpu_seconds_total counter"));
        let sample = |name: &str| -> f64 {
            let prefix = format!("{name} ");
            lines
                .iter()
                .find_map(|line| line.strip_prefix(prefix.as_str()))
                .and_then(|v| v.parse().ok())
                .expect("metric sample present")
        };
        let rss = sample("sace_process_rss_bytes");
        assert!(
            rss > 1_000_000.0,
            "live test process RSS is positive: {rss}"
        );
        assert!(sample("sace_process_cpu_seconds_total") >= 0.0);
    }

    #[tokio::test]
    async fn metrics_response_uses_prometheus_content_type() {
        let metrics = ServerMetrics::new();
        ServerMetrics::inc(&metrics.commits_total);
        let response = prometheus_response(&metrics);
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some(PROMETHEUS_CONTENT_TYPE)
        );
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let text = String::from_utf8(body.to_vec()).unwrap();
        assert!(text.lines().any(|line| line == "sace_commits_total 1"));
    }

    #[tokio::test]
    async fn rate_limit_response_is_429_with_retry_after_and_json_body() {
        let response = rate_limit_response(7);
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(
            response
                .headers()
                .get(header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok()),
            Some("7")
        );
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["ok"], false);
        assert_eq!(json["error"]["code"], "rate_limited");
        assert_eq!(json["error"]["retry_after_secs"], 7);

        let clamped = rate_limit_response(0);
        assert_eq!(
            clamped
                .headers()
                .get(header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok()),
            Some("1")
        );
    }

    #[test]
    fn limiter_verdict_feeds_the_429_response() {
        let limiter = AgentRateLimiter::new(1, 1, 30_000);
        assert_eq!(limiter.check_allow("a", 0), Ok(()));
        let retry_after = limiter.check_allow("a", 0).unwrap_err();
        assert_eq!(retry_after, 30);
        let response = rate_limit_response(retry_after);
        assert_eq!(
            response
                .headers()
                .get(header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok()),
            Some("30")
        );
    }
}
