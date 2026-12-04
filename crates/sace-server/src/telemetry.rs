//! Local, metadata-only MCP workflow telemetry.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{SyncSender, sync_channel};
use std::sync::{Mutex, OnceLock};

const FILE_NAME: &str = "agent-metrics.jsonl";
const ROTATE_BYTES: u64 = 20 * 1024 * 1024;
const QUEUE_CAPACITY: usize = 1024;

static WRITE_LOCK: Mutex<()> = Mutex::new(());

/// A bounded queue for best-effort logging off the MCP request path.
#[derive(Debug)]
pub struct TelemetryLogger {
    pending: SyncSender<MetricEvent>,
}

impl TelemetryLogger {
    pub(crate) fn from_env(data_dir: &Path) -> Option<Self> {
        if std::env::var("SACE_TELEMETRY").is_ok_and(|value| {
            ["0", "false", "off"]
                .iter()
                .any(|off| value.trim().eq_ignore_ascii_case(off))
        }) {
            return None;
        }
        let path = log_path(data_dir);
        let (pending, events) = sync_channel(QUEUE_CAPACITY);
        std::thread::Builder::new()
            .name("sace-telemetry".into())
            .spawn(move || {
                for event in events {
                    let _ = append_event(&path, &event, ROTATE_BYTES);
                }
            })
            .ok()?;
        Some(Self { pending })
    }

    pub(crate) fn record(&self, event: MetricEvent) {
        let _ = self.pending.try_send(event);
    }
}

pub(crate) fn log_path(data_dir: &Path) -> PathBuf {
    std::env::var_os("SACE_TELEMETRY_PATH")
        .filter(|path| !path.is_empty())
        .map_or_else(|| data_dir.join(FILE_NAME), PathBuf::from)
}

fn rotated_path(path: &Path) -> PathBuf {
    let mut rotated = path.as_os_str().to_os_string();
    rotated.push(".1");
    PathBuf::from(rotated)
}

fn open_private(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

        options.mode(0o600);
        let file = options.open(path)?;
        let mode = file.metadata()?.permissions().mode();
        if mode & 0o777 != 0o600 {
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
        }
        Ok(file)
    }
    #[cfg(not(unix))]
    options.open(path)
}

fn append_event(path: &Path, event: &MetricEvent, rotate_bytes: u64) -> io::Result<()> {
    let mut line = serde_json::to_vec(event)?;
    line.push(b'\n');

    // Different AppState instances may share an override path. Only writer threads take this lock.
    let _guard = WRITE_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        fs::create_dir_all(parent)?;
    }
    let mut file = open_private(path)?;
    let size = file.metadata()?.len();
    let line_bytes = u64::try_from(line.len()).unwrap_or(u64::MAX);
    if size > 0 && size.saturating_add(line_bytes) > rotate_bytes {
        drop(file);
        fs::rename(path, rotated_path(path))?;
        file = open_private(path)?;
    }
    file.write_all(&line)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(test, derive(Default))]
pub(crate) struct MetricEvent {
    pub ts_ms: u64,
    pub repo: String,
    /// Non-secret [`crate::session_token::session_tag`] of the MCP session (12 hex chars; older
    /// logs hold the full SHA-256 hex). Empty when absent, so lines that predate the field parse.
    #[serde(default)]
    pub session_id: String,
    pub agent_id: String,
    /// Sanitized MCP `clientInfo.name` of the session (e.g. `claude-code`), when it sent one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_name: Option<String>,
    pub tool: String,
    pub ok: bool,
    pub duration_ms: u64,
    pub request_bytes: usize,
    pub response_bytes: usize,
    pub truncated: bool,
    pub error_code: Option<String>,
    pub branch: Option<String>,
    pub staged_symbols: Option<usize>,
    pub test_command: Option<String>,
    pub test_passed: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_profile: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub committed: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub written_symbols: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sgp_steps: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_rebase_retries: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rebase_outcome: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub two_phase_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sibling_additions_shown: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sibling_additions_reused: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub in_flight_overlap_warnings: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seam_signals_count: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub needs_consolidation: Option<bool>,
}

impl MetricEvent {
    pub(crate) fn start(
        ts_ms: u64,
        repo: &str,
        session: &str,
        agent: &str,
        params: &Value,
        request_bytes: usize,
    ) -> Self {
        let tool = tool_name(&params["name"]);
        let args = &params["arguments"];
        Self {
            ts_ms,
            repo: redact_id(repo),
            // A stable, non-secret grouping key: never the signed session token itself.
            session_id: crate::session_token::session_tag(session),
            agent_id: redact_id(agent),
            client_name: None,
            tool: tool.to_owned(),
            ok: false,
            duration_ms: 0,
            request_bytes,
            response_bytes: 0,
            truncated: false,
            error_code: None,
            branch: if tool == "sgp" {
                branch(tool, &args["tx"])
            } else {
                branch(tool, args)
            },
            staged_symbols: matches!(tool, "stage_batch" | "apply_edits")
                .then(|| args["ops"].as_array().map(Vec::len))
                .flatten(),
            test_command: match tool {
                "run_tests" => request_test_program(args),
                "sgp" => args["steps"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|step| step["op"] == "test")
                    .find_map(request_test_program),
                _ => None,
            },
            test_passed: None,
            tool_profile: None,
            committed: None,
            written_symbols: None,
            sgp_steps: None,
            auto_rebase_retries: None,
            rebase_outcome: None,
            two_phase_path: None,
            sibling_additions_shown: None,
            sibling_additions_reused: None,
            in_flight_overlap_warnings: None,
            seam_signals_count: None,
            needs_consolidation: None,
        }
    }

    // Legacy rows stored the full session hash. Its prefix is the current session tag.
    fn session_key(&self) -> &str {
        let id = self.session_id.as_str();
        if id.len() == 64 && id.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return id
                .get(..crate::session_token::SESSION_TAG_LEN)
                .unwrap_or(id);
        }
        id
    }

    pub(crate) fn finish(mut self, reply: &Value, response: Option<&Value>, now_ms: u64) -> Self {
        self.duration_ms = now_ms.saturating_sub(self.ts_ms);
        self.response_bytes = json_bytes(reply);
        let response = response.unwrap_or(&Value::Null);
        let result = &response["result"];
        self.ok = response["ok"].as_bool().unwrap_or(false);
        self.truncated = result["truncated"] == true;
        if !self.ok {
            self.error_code = Some(error_code(reply, result));
        }
        if let Some(target) = branch(&self.tool, result) {
            self.branch = Some(target);
        }
        if matches!(self.tool.as_str(), "stage_batch" | "apply_edits" | "commit") {
            self.staged_symbols = result["op_count"]
                .as_u64()
                .and_then(|count| usize::try_from(count).ok())
                .or_else(|| result["written_symbols"].as_array().map(Vec::len))
                .or(self.staged_symbols);
        }
        match self.tool.as_str() {
            "sgp" => self.finish_sgp(result),
            "run_tests" => self.test_passed = result["passed"].as_bool(),
            "rebase_tx" => self.rebase_outcome = rebase_outcome(result, self.ok),
            "diff_refs" => self.record_seams(result),
            "export_pr" => self.record_seams(&result["consolidation"]),
            tool if is_commit(tool) => self.record_commit(result, self.ok),
            _ => {}
        }
        let warnings = &response["warnings"];
        self.sibling_additions_shown = sum_counts(
            count(&warnings["sibling_additions"]),
            count(&warnings["branch_additions"]),
        );
        self.sibling_additions_reused = count(&warnings["sibling_additions_reused"])
            .or_else(|| count(&result["sibling_additions_reused"]));
        self.in_flight_overlap_warnings = count(&warnings["in_flight_overlap"]);
        self
    }

    fn record_commit(&mut self, result: &Value, committed: bool) {
        self.committed = Some(committed);
        self.auto_rebase_retries = count(&result["auto_rebase_retries"]);
        if committed {
            self.written_symbols = count(&result["written_symbols"])
                .or_else(|| count(&result["written_symbols_count"]));
            self.two_phase_path = result
                .pointer("/two_phase/path")
                .or_else(|| result.get("two_phase_path"))
                .and_then(Value::as_str)
                .filter(|path| matches!(*path, "fast_forward" | "orthogonal" | "revalidated"))
                .map(ToOwned::to_owned);
        }
    }

    fn record_seams(&mut self, result: &Value) {
        self.seam_signals_count =
            count(&result["signal_count"]).or_else(|| count(&result["seam_signals"]));
        self.needs_consolidation = result["needs_consolidation"].as_bool();
    }

    fn finish_sgp(&mut self, result: &Value) {
        self.committed = Some(false);
        let failure = &result["error"];
        let detail = &failure["detail"];
        if failure["op"] == "commit" && is_coordination_conflict(detail) {
            self.error_code = Some("WriteConflict".to_owned());
        }
        let failed_step_executed = detail.is_object()
            && !matches!(
                failure["code"].as_str(),
                Some("invalid_ref" | "ambiguous_target")
            );
        self.sgp_steps = result["steps"]
            .as_array()
            .map(|steps| steps.len() + usize::from(failed_step_executed));
        for step in result["steps"].as_array().into_iter().flatten() {
            let outcome = &step["result"];
            self.truncated |= outcome["truncated"] == true;
            match step["op"].as_str() {
                Some("commit") => self.record_commit(outcome, true),
                Some("test") => {
                    if let Some(passed) = outcome["passed"].as_bool() {
                        self.test_passed = Some(self.test_passed.unwrap_or(true) && passed);
                    }
                }
                Some("diff") if outcome["needs_consolidation"].is_boolean() => {
                    self.record_seams(outcome);
                }
                _ => {}
            }
        }
        if failure["op"] == "test" {
            self.truncated |= detail["truncated"] == true;
            if let Some(passed) = detail["passed"].as_bool() {
                self.test_passed = Some(self.test_passed.unwrap_or(true) && passed);
            }
        }
        self.auto_rebase_retries = count(&result["auto_rebase_retries"])
            .or_else(|| count(&detail["auto_rebase_retries"]))
            .or(self.auto_rebase_retries);
    }
}

fn tool_name(name: &Value) -> &str {
    static NAMES: OnceLock<BTreeSet<String>> = OnceLock::new();
    let Some(name) = name.as_str() else {
        return "invalid_tool";
    };
    let names = NAMES.get_or_init(|| {
        sace_mcp::McpServer::tool_schemas_for(sace_mcp::ToolProfile::Full)
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|tool| tool["name"].as_str().map(ToOwned::to_owned))
            .collect()
    });
    if matches!(name, "initialize" | "sgp") || names.contains(name) {
        name
    } else {
        "unknown_tool"
    }
}

fn redact_id(value: &str) -> String {
    if value.contains(crate::auth::TOKEN_PREFIX) {
        "redacted".to_owned()
    } else {
        value.to_owned()
    }
}

fn label(value: &str) -> Option<&str> {
    (!value.is_empty()
        && value.len() <= 160
        && !value.contains(crate::auth::TOKEN_PREFIX)
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-/@".contains(&byte)))
    .then_some(value)
}

fn branch(tool: &str, value: &Value) -> Option<String> {
    if matches!(tool, "unknown_tool" | "invalid_tool") {
        return None;
    }
    let field = if matches!(tool, "create_branch" | "delete_branch") {
        "name"
    } else {
        "branch"
    };
    ["target_ref", "ref", field].into_iter().find_map(|key| {
        let branch = value[key].as_str().and_then(label)?;
        (!branch.starts_with('/') && !branch.contains("..")).then(|| branch.to_owned())
    })
}

fn test_program(command: &Value) -> Option<String> {
    let executable = command.as_str()?;
    if executable.bytes().any(|byte| byte.is_ascii_whitespace()) {
        return None;
    }
    let basename = executable.rsplit(['/', '\\']).next()?;
    label(basename).map(ToOwned::to_owned)
}

fn error_code(reply: &Value, result: &Value) -> String {
    if let Some(code) = result["code"]
        .as_str()
        .or_else(|| result["error_code"].as_str())
        .or_else(|| result["error"]["code"].as_str())
        .or_else(|| reply.pointer("/error/data/code").and_then(Value::as_str))
        .filter(|code| {
            code.len() <= 48
                && label(code).is_some()
                && code
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        })
    {
        return code.to_owned();
    }
    if let Some(code) = reply.pointer("/error/code").and_then(Value::as_i64) {
        return format!("RPC{code}");
    }
    let message = result["error"].as_str().unwrap_or_default();
    if result["conflict"] == true || message.starts_with("write conflict") {
        "WriteConflict"
    } else if message.starts_with("stale read") {
        "StaleRead"
    } else if result["diagnostics"].is_array() || message.starts_with("validation failed") {
        "ValidationFailed"
    } else {
        "ToolError"
    }
    .to_owned()
}

#[derive(Default)]
struct ByteCount(usize);

impl Write for ByteCount {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0 = self.0.saturating_add(bytes.len());
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub(crate) fn json_bytes(value: &Value) -> usize {
    let mut count = ByteCount::default();
    let _ = serde_json::to_writer(&mut count, value);
    count.0
}

#[derive(Clone, Copy, Default)]
pub(crate) struct StatsFilter<'a> {
    pub since_ms: Option<u64>,
    pub repo: Option<&'a str>,
    pub agent: Option<&'a str>,
}

impl StatsFilter<'_> {
    fn matches(&self, event: &MetricEvent) -> bool {
        self.since_ms.is_none_or(|since| event.ts_ms >= since)
            && self.repo.is_none_or(|repo| event.repo == repo)
            && self.agent.is_none_or(|agent| event.agent_id == agent)
    }
}

#[derive(Debug, Default, Serialize)]
pub(crate) struct StatsReport {
    pub total_calls: usize,
    pub ok_calls: usize,
    pub failed_calls: usize,
    pub total_commits: usize,
    /// `None` (JSON `null`) without commits: a ratio over nothing is undefined, not 0.
    pub calls_per_commit: Option<f64>,
    pub total_response_bytes: usize,
    pub avg_response_bytes: Option<f64>,
    pub truncated_calls: usize,
    pub overall_p50_ms: Option<u64>,
    pub overall_p95_ms: Option<u64>,
    pub total_duration_ms: u64,
    pub tools: BTreeMap<String, ToolStats>,
    pub error_codes: BTreeMap<String, usize>,
    pub friction_hints: Vec<String>,
    pub coordination: CoordinationScorecard,
}

#[derive(Debug, Serialize)]
pub(crate) struct ToolStats {
    pub calls: usize,
    pub failures: usize,
    pub p50_ms: Option<u64>,
    pub p95_ms: Option<u64>,
    pub total_ms: u64,
    pub avg_response_bytes: Option<f64>,
}

#[derive(Default)]
struct ToolSamples {
    durations: Vec<u64>,
    failures: usize,
    bytes: usize,
    total_ms: u64,
}

impl ToolSamples {
    fn record(&mut self, event: &MetricEvent) {
        self.durations.push(event.duration_ms);
        self.failures += usize::from(!event.ok);
        self.bytes = self.bytes.saturating_add(event.response_bytes);
        self.total_ms = self.total_ms.saturating_add(event.duration_ms);
    }

    fn summarize(mut self) -> ToolStats {
        self.durations.sort_unstable();
        let calls = self.durations.len();
        ToolStats {
            calls,
            failures: self.failures,
            p50_ms: percentile(&self.durations, 50),
            p95_ms: percentile(&self.durations, 95),
            total_ms: self.total_ms,
            avg_response_bytes: ratio(self.bytes, calls),
        }
    }
}

/// Nearest-rank percentile of sorted samples; `None` when there are no samples (a percentile
/// of nothing is undefined, not 0).
pub(crate) fn percentile(sorted: &[u64], percent: usize) -> Option<u64> {
    let rank = sorted.len().saturating_mul(percent).div_ceil(100);
    sorted.get(rank.saturating_sub(1)).copied()
}

/// `numerator / denominator`; `None` for a zero denominator (undefined, never a fake 0), so
/// `sace stats --json` emits `null` and the human report `n/a`.
#[expect(
    clippy::cast_precision_loss,
    reason = "scorecard averages are approximate"
)]
pub(crate) fn ratio(numerator: usize, denominator: usize) -> Option<f64> {
    (denominator != 0).then(|| numerator as f64 / denominator as f64)
}

/// A rendered optional statistic: `n/a` when it is undefined.
struct Shown<T>(Option<T>, fn(T) -> String);

impl<T: Copy> std::fmt::Display for Shown<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let text = self.0.map_or_else(|| "n/a".to_owned(), self.1);
        f.pad(&text)
    }
}

fn na_ms(value: Option<u64>) -> Shown<u64> {
    Shown(value, |value| format!("{value} ms"))
}

fn na_count(value: Option<u64>) -> Shown<u64> {
    Shown(value, |value| value.to_string())
}

fn na_decimal(value: Option<f64>, places: usize) -> Shown<f64> {
    match places {
        0 => Shown(value, |value| format!("{value:.0}")),
        _ => Shown(value, |value| format!("{value:.1}")),
    }
}

fn na_percent(value: Option<f64>) -> Shown<f64> {
    Shown(value, |value| format!("{:.1}%", value * 100.0))
}

fn is_commit(tool: &str) -> bool {
    matches!(tool, "commit" | "apply_edits" | "merge_branches")
}

pub(crate) fn summarize(events: &[MetricEvent], filter: StatsFilter<'_>) -> StatsReport {
    let events: Vec<_> = events
        .iter()
        .filter(|event| filter.matches(event))
        .collect();
    let mut report = StatsReport {
        total_calls: events.len(),
        ..StatsReport::default()
    };
    let mut totals = ToolSamples::default();
    let mut tools = BTreeMap::<&str, ToolSamples>::new();
    for event in &events {
        totals.record(event);
        tools.entry(&event.tool).or_default().record(event);
        report.total_commits += usize::from(coordination::committed(event));
        report.truncated_calls += usize::from(event.truncated);
        if let Some(code) = &event.error_code {
            *report.error_codes.entry(code.clone()).or_default() += 1;
        }
    }
    report.total_response_bytes = totals.bytes;
    let overall = totals.summarize();
    report.avg_response_bytes = overall.avg_response_bytes;
    report.total_duration_ms = overall.total_ms;
    report.overall_p50_ms = overall.p50_ms;
    report.overall_p95_ms = overall.p95_ms;
    report.failed_calls = overall.failures;
    report.ok_calls = report.total_calls - report.failed_calls;
    report.calls_per_commit = ratio(report.total_calls, report.total_commits);
    report.tools = tools
        .into_iter()
        .map(|(tool, samples)| (tool.to_owned(), samples.summarize()))
        .collect();
    report.coordination = coordination::build_coordination(&events);
    report.friction_hints = friction_hints(&events, &report);
    report
}

#[derive(Default)]
struct SessionWorkflow {
    read_streak: usize,
    manual: ManualWorkflow,
    uses_compound_edits: bool,
    initialized: bool,
    committed: bool,
}

fn friction_hints(events: &[&MetricEvent], report: &StatsReport) -> Vec<String> {
    let mut hints = Vec::new();
    let mut sessions = BTreeMap::<(&str, &str), SessionWorkflow>::new();
    let mut read_bursts = 0;
    let mut commit_attempts = 0_usize;
    let mut conflicts = 0;
    let mut oversized = 0;
    for event in events {
        let session = sessions
            .entry((&event.repo, event.session_key()))
            .or_default();
        session.uses_compound_edits |= matches!(event.tool.as_str(), "sgp" | "apply_edits")
            || event.tool_profile.as_deref() == Some("sgp");
        session.initialized |= event.tool == "initialize" && event.ok;
        session.committed |= coordination::committed(event);
        if event.tool == "read_symbol" {
            session.read_streak += 1;
            read_bursts += usize::from(session.read_streak == 3);
        } else {
            session.read_streak = 0;
        }
        session.manual = match (session.manual, event.tool.as_str(), event.ok) {
            (ManualWorkflow::None, "begin_tx", true) => ManualWorkflow::Began,
            (ManualWorkflow::Began, "commit", _) => ManualWorkflow::Committed,
            (state, _, _) => state,
        };
        let conflict = coordination::coordination_conflict(event);
        let landed = coordination::committed(event);
        commit_attempts +=
            usize::from(is_commit(&event.tool) || event.tool == "sgp" && (landed || conflict));
        conflicts += usize::from(conflict && event.tool != "rebase_tx");
        oversized += usize::from(
            landed
                && event
                    .written_symbols
                    .or(event.staged_symbols)
                    .is_some_and(|n| n > 20),
        );
    }
    if read_bursts > 0 {
        hints.push(format!(
            "Sequential read_symbol bursts ({read_bursts}). Try read_symbols or read_neighborhood."
        ));
    }
    if let Some(tests) = report.tools.get("run_tests")
        && tests.total_ms > report.total_duration_ms / 2
    {
        let percent = u128::from(tests.total_ms) * 100 / u128::from(report.total_duration_ms);
        let slowest = events
            .iter()
            .filter(|event| event.tool == "run_tests")
            .max_by_key(|event| event.duration_ms)
            .and_then(|event| event.test_command.as_deref())
            .unwrap_or("unknown");
        hints.push(format!(
            "run_tests took {percent}% of tool time. Slowest test program was {slowest}."
        ));
    }
    if report.total_calls >= 5 && report.truncated_calls > report.total_calls / 10 {
        hints.push(format!(
            "{}/{} replies were truncated. Try narrower filters, compact=true, or read_neighborhood.",
            report.truncated_calls, report.total_calls
        ));
    }
    if sessions.values().any(|session| {
        matches!(session.manual, ManualWorkflow::Committed) && !session.uses_compound_edits
    }) {
        hints.push("Try apply_edits to stage and commit in one call.".to_owned());
    }
    if commit_attempts > 0 && conflicts >= commit_attempts.saturating_mul(15).div_ceil(100) {
        hints.push(format!(
            "Possible hot-spot contention. {conflicts}/{commit_attempts} commit attempts hit conflicts or stale reads. Try smaller slices or disjoint symbol assignments."
        ));
    }
    if oversized > 0 {
        hints.push(format!(
            "Commits writing more than 20 symbols ({oversized}). Try smaller compiling slices."
        ));
    }
    let idle = sessions
        .values()
        .filter(|session| session.initialized && !session.committed)
        .count();
    if idle > 0 {
        hints.push(format!("Initialized sessions with zero commits ({idle})."));
    }
    hints
}

pub(crate) fn parse_duration_ms(input: &str) -> Option<u64> {
    let (amount, unit) = input.split_at_checked(input.len().checked_sub(1)?)?;
    let multiplier = match unit {
        "m" => 60_000,
        "h" => 3_600_000,
        "d" => 86_400_000,
        _ => return None,
    };
    if amount.is_empty() || !amount.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    amount.parse::<u64>().ok()?.checked_mul(multiplier)
}

pub(crate) fn read_events(path: &Path) -> io::Result<Vec<MetricEvent>> {
    let mut events = Vec::new();
    for path in [rotated_path(path).as_path(), path] {
        let file = match File::open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        let mut reader = BufReader::new(file);
        let mut line = Vec::new();
        while reader.read_until(b'\n', &mut line)? > 0 {
            // A crash or a concurrent append can leave an incomplete final line.
            if let Ok(event) = serde_json::from_slice(&line) {
                events.push(event);
            }
            line.clear();
        }
    }
    Ok(events)
}

pub(crate) fn format_report(report: &StatsReport) -> String {
    use std::fmt::Write as _;

    let mut out = String::from("SACE workflow stats\n");
    let _ = writeln!(
        out,
        "Calls      {} ({} ok, {} failed, {} truncated)\n\
         Commits    {} ({} calls per commit)\n\
         Responses  {} bytes ({} average)\n\
         Latency    {} ms total · p50 {} · p95 {}",
        report.total_calls,
        report.ok_calls,
        report.failed_calls,
        report.truncated_calls,
        report.total_commits,
        na_decimal(report.calls_per_commit, 1),
        report.total_response_bytes,
        na_decimal(report.avg_response_bytes, 0),
        report.total_duration_ms,
        na_ms(report.overall_p50_ms),
        na_ms(report.overall_p95_ms),
    );
    coordination::format_coordination(&mut out, &report.coordination);
    if !report.tools.is_empty() {
        let _ = writeln!(
            out,
            "\n{:<23} {:>7} {:>7} {:>8} {:>8} {:>9} {:>9}",
            "Tool", "Calls", "Failed", "p50 ms", "p95 ms", "Total ms", "Avg bytes"
        );
        for (tool, stats) in &report.tools {
            let _ = writeln!(
                out,
                "{tool:<23} {:>7} {:>7} {:>8} {:>8} {:>9} {:>9}",
                stats.calls,
                stats.failures,
                na_count(stats.p50_ms),
                na_count(stats.p95_ms),
                stats.total_ms,
                na_decimal(stats.avg_response_bytes, 0),
            );
        }
    }
    if !report.error_codes.is_empty() {
        out.push_str("\nErrors\n");
        for (code, count) in &report.error_codes {
            let _ = writeln!(out, "- {code} ({count})");
        }
    }
    if !report.friction_hints.is_empty() {
        out.push_str("\nFriction hints\n");
        for hint in &report.friction_hints {
            let _ = writeln!(out, "- {hint}");
        }
    }
    out
}

fn request_test_program(args: &Value) -> Option<String> {
    test_program(&args["command"]).or_else(|| {
        let program = args["commands"].as_array()?.first()?.as_array()?.first()?;
        test_program(program)
    })
}

fn count(value: &Value) -> Option<usize> {
    value
        .as_u64()
        .and_then(|count| usize::try_from(count).ok())
        .or_else(|| value.as_array().map(Vec::len))
}

fn sum_counts(a: Option<usize>, b: Option<usize>) -> Option<usize> {
    (a.is_some() || b.is_some()).then(|| a.unwrap_or(0).saturating_add(b.unwrap_or(0)))
}

fn rebase_outcome(result: &Value, ok: bool) -> Option<String> {
    let outcome = if is_coordination_conflict(result) {
        "conflict"
    } else if !ok {
        return None;
    } else if result["base_changed"] == false || result["noop"] == true {
        "noop"
    } else {
        "clean"
    };
    Some(outcome.to_owned())
}

fn is_coordination_conflict(result: &Value) -> bool {
    let has_conflicting_items = ["conflicting_symbols", "conflicting_containers"]
        .iter()
        .any(|key| {
            result[*key]
                .as_array()
                .is_some_and(|items| !items.is_empty())
        });
    has_conflicting_items
        || result["conflict"] == true && result["needs_rebase"] != true
        || matches!(
            result["code"].as_str(),
            Some("WriteConflict" | "StaleRead" | "write_conflict" | "stale_read_conflict")
        )
        || result["error"].as_str().is_some_and(|message| {
            message.starts_with("write conflict") || message.starts_with("container conflict")
        })
}

/// Coordination metrics shared by the CLI and the status API.
#[derive(Debug, Default, Serialize)]
pub(crate) struct CoordinationScorecard {
    pub unique_sessions: usize,
    pub peak_concurrent_sessions: usize,
    /// Undefined (`None`, JSON `null`) without a session that committed.
    pub ttfc_p50_ms: Option<u64>,
    pub ttfc_p95_ms: Option<u64>,
    pub sessions_with_commits: usize,
    pub clean_rebases: usize,
    pub conflict_aborts: usize,
    /// Undefined without any rebase outcome (clean or conflicting).
    pub clean_rebase_rate: Option<f64>,
    pub mvcc_paths: coordination::MvccPaths,
    pub sibling_additions_shown: usize,
    pub sibling_additions_reused: usize,
    /// Undefined when no sibling addition was shown.
    pub sibling_reuse_rate: Option<f64>,
    pub in_flight_overlap_warnings: usize,
    pub written_symbols_p50: Option<u64>,
    pub written_symbols_p95: Option<u64>,
    pub commits_per_session: Option<f64>,
    pub sgp_calls: usize,
    pub sgp_avg_steps: Option<f64>,
    pub sgp_first_try_valid_rate: Option<f64>,
    pub auto_rebase_saves: usize,
    pub seam_waves_checked: usize,
    pub seam_waves_needing_consolidation: usize,
    pub seam_smell_rate: Option<f64>,
    pub seam_avg_signals: Option<f64>,
}

mod coordination {
    use super::{
        CoordinationScorecard, MetricEvent, is_commit, na_count, na_decimal, na_ms, na_percent,
        percentile, ratio,
    };
    use serde::Serialize;
    use std::collections::BTreeMap;

    #[derive(Debug, Default, Serialize)]
    pub(crate) struct MvccPaths {
        pub fast_forward: usize,
        pub orthogonal: usize,
        pub revalidated: usize,
        pub write_conflict: usize,
    }

    struct ObservedSession<'a> {
        first_seen: u64,
        last_seen: u64,
        initialized: Option<u64>,
        first_commit: Option<u64>,
        commits: usize,
        branches: BTreeMap<&'a str, (u64, u64)>,
    }

    impl<'a> ObservedSession<'a> {
        fn new(event: &MetricEvent) -> Self {
            Self {
                first_seen: event.ts_ms,
                last_seen: event.ts_ms,
                initialized: None,
                first_commit: None,
                commits: 0,
                branches: BTreeMap::new(),
            }
        }

        fn record(&mut self, event: &'a MetricEvent) {
            let finished = event.ts_ms.saturating_add(event.duration_ms);
            self.first_seen = self.first_seen.min(event.ts_ms);
            self.last_seen = self.last_seen.max(finished);
            if event.tool == "initialize" && event.ok {
                self.initialized = Some(
                    self.initialized
                        .map_or(event.ts_ms, |ts| ts.min(event.ts_ms)),
                );
            }
            if committed(event) {
                self.first_commit = Some(self.first_commit.map_or(finished, |ts| ts.min(finished)));
                self.commits += 1;
            }
            if let Some(branch) = event.branch.as_deref() {
                let span = self
                    .branches
                    .entry(branch)
                    .or_insert((event.ts_ms, finished));
                span.0 = span.0.min(event.ts_ms);
                span.1 = span.1.max(finished);
            }
        }

        fn time_to_first_commit(&self) -> Option<u64> {
            Some(
                self.first_commit?
                    .saturating_sub(self.initialized.unwrap_or(self.first_seen)),
            )
        }
    }

    #[derive(Default)]
    struct CoordinationSamples<'a> {
        score: CoordinationScorecard,
        sessions: BTreeMap<(&'a str, &'a str), ObservedSession<'a>>,
        writes: Vec<u64>,
        sgp_steps: usize,
        sgp_valid: usize,
        sgp_validation_outcomes: usize,
        clean_retries: usize,
        seam_signals: usize,
        seam_signal_samples: usize,
    }

    impl<'a> CoordinationSamples<'a> {
        fn record(&mut self, event: &'a MetricEvent) {
            if !event.session_id.is_empty() {
                self.sessions
                    .entry((&event.repo, event.session_key()))
                    .or_insert_with(|| ObservedSession::new(event))
                    .record(event);
            }
            let retries = event.auto_rebase_retries.unwrap_or(0);
            self.clean_retries = self.clean_retries.saturating_add(retries);
            if committed(event) {
                if let Some(count) = event.written_symbols.or(event.staged_symbols) {
                    self.writes.push(u64::try_from(count).unwrap_or(u64::MAX));
                }
                self.score.auto_rebase_saves = self.score.auto_rebase_saves.saturating_add(retries);
            }
            self.score.clean_rebases +=
                usize::from(event.rebase_outcome.as_deref() == Some("clean"));
            self.score.conflict_aborts += usize::from(coordination_conflict(event));
            let paths = &mut self.score.mvcc_paths;
            match event.two_phase_path.as_deref() {
                Some("fast_forward") => paths.fast_forward += 1,
                Some("orthogonal") => paths.orthogonal += 1,
                Some("revalidated") => paths.revalidated += 1,
                _ if write_conflict(event) => paths.write_conflict += 1,
                _ => {}
            }
            self.score.sibling_additions_shown = self
                .score
                .sibling_additions_shown
                .saturating_add(event.sibling_additions_shown.unwrap_or(0));
            self.score.sibling_additions_reused = self
                .score
                .sibling_additions_reused
                .saturating_add(event.sibling_additions_reused.unwrap_or(0));
            self.score.in_flight_overlap_warnings = self
                .score
                .in_flight_overlap_warnings
                .saturating_add(event.in_flight_overlap_warnings.unwrap_or(0));
            if event.tool == "sgp" {
                self.score.sgp_calls += 1;
                self.sgp_steps = self.sgp_steps.saturating_add(event.sgp_steps.unwrap_or(0));
                if let Some(valid) = sgp_validity(event) {
                    self.sgp_validation_outcomes += 1;
                    self.sgp_valid += usize::from(valid);
                }
            }
            if let Some(needs_consolidation) = event.needs_consolidation {
                self.score.seam_waves_checked += 1;
                self.score.seam_waves_needing_consolidation += usize::from(needs_consolidation);
                if let Some(signals) = event.seam_signals_count {
                    self.seam_signals = self.seam_signals.saturating_add(signals);
                    self.seam_signal_samples += 1;
                }
            }
        }

        fn finish(mut self) -> CoordinationScorecard {
            let score = &mut self.score;
            score.unique_sessions = self.sessions.len();
            score.peak_concurrent_sessions = peak_concurrent_sessions(&self.sessions);
            let mut ttfc: Vec<_> = self
                .sessions
                .values()
                .filter_map(ObservedSession::time_to_first_commit)
                .collect();
            ttfc.sort_unstable();
            score.sessions_with_commits = ttfc.len();
            score.ttfc_p50_ms = percentile(&ttfc, 50);
            score.ttfc_p95_ms = percentile(&ttfc, 95);
            let commits = self.sessions.values().map(|session| session.commits).sum();
            score.commits_per_session = ratio(commits, score.unique_sessions);

            self.writes.sort_unstable();
            score.written_symbols_p50 = percentile(&self.writes, 50);
            score.written_symbols_p95 = percentile(&self.writes, 95);
            let clean = score.clean_rebases.saturating_add(self.clean_retries);
            score.clean_rebase_rate = ratio(clean, clean.saturating_add(score.conflict_aborts));
            score.sibling_reuse_rate = ratio(
                score.sibling_additions_reused,
                score.sibling_additions_shown,
            );
            score.sgp_avg_steps = ratio(self.sgp_steps, score.sgp_calls);
            score.sgp_first_try_valid_rate = ratio(self.sgp_valid, self.sgp_validation_outcomes);
            score.seam_smell_rate = ratio(
                score.seam_waves_needing_consolidation,
                score.seam_waves_checked,
            );
            score.seam_avg_signals = ratio(self.seam_signals, self.seam_signal_samples);
            self.score
        }
    }

    pub(super) fn build_coordination(events: &[&MetricEvent]) -> CoordinationScorecard {
        let mut samples = CoordinationSamples::default();
        for event in events {
            samples.record(event);
        }
        samples.finish()
    }

    pub(super) fn committed(event: &MetricEvent) -> bool {
        event
            .committed
            .unwrap_or_else(|| event.ok && is_commit(&event.tool))
    }

    fn write_conflict(event: &MetricEvent) -> bool {
        matches!(
            event.error_code.as_deref(),
            Some("WriteConflict" | "write_conflict" | "conflict")
        )
    }

    pub(super) fn coordination_conflict(event: &MetricEvent) -> bool {
        event.rebase_outcome.as_deref() == Some("conflict")
            || (is_commit(&event.tool) || event.tool == "sgp")
                && (write_conflict(event)
                    || matches!(
                        event.error_code.as_deref(),
                        Some("StaleRead" | "stale_read_conflict")
                    ))
    }

    fn sgp_validity(event: &MetricEvent) -> Option<bool> {
        match event.error_code.as_deref() {
            Some(
                "invalid_arguments" | "invalid_op" | "invalid_ref" | "bad_step_reference"
                | "unknown_handle" | "incomplete_target" | "target_not_found" | "ambiguous_target"
                | "RPC-32602",
            ) => Some(false),
            Some("test_failed" | "conflict" | "needs_rebase") => Some(true),
            _ => (event.ok || event.sgp_steps.is_some_and(|steps| steps > 0)).then_some(true),
        }
    }

    // A session is observable from its first event through the completion of its last event.
    // Compute the peak on any one repository and branch. Branchless calls extend a session's
    // span when exactly one branch is known (or when all calls use the default branch).
    fn peak_concurrent_sessions(sessions: &BTreeMap<(&str, &str), ObservedSession<'_>>) -> usize {
        let mut branches = BTreeMap::<(&str, &str), BTreeMap<u64, (usize, usize)>>::new();
        for (&(repo, _), session) in sessions {
            if session.branches.len() <= 1 {
                let branch = session.branches.keys().next().copied().unwrap_or("main");
                let times = branches.entry((repo, branch)).or_default();
                times.entry(session.first_seen).or_default().0 += 1;
                times.entry(session.last_seen).or_default().1 += 1;
            } else {
                for (&branch, &(start, end)) in &session.branches {
                    let times = branches.entry((repo, branch)).or_default();
                    times.entry(start).or_default().0 += 1;
                    times.entry(end).or_default().1 += 1;
                }
            }
        }
        let mut peak = 0;
        for timeline in branches.values() {
            let mut active = 0;
            for &(starts, ends) in timeline.values() {
                active += starts;
                peak = peak.max(active);
                active -= ends;
            }
        }
        peak
    }

    pub(super) fn format_coordination(out: &mut String, score: &CoordinationScorecard) {
        use std::fmt::Write as _;

        let _ = writeln!(
            out,
            "\nCoordination scorecard\n\
             Sessions     {} observed · {} peak on one branch · {} with commits\n\
             First commit p50 {} · p95 {}\n\
             Rebases      {} clean · {} conflict aborts · {} clean incl. automatic retries\n\
             MVCC paths   {} fast-forward · {} orthogonal · {} revalidated · {} write conflicts\n\
             Sibling reuse {}/{} additions ({}) · {} in-flight overlap warnings\n\
             Commit size  p50 {} symbols · p95 {} symbols · {} commits per session\n\
             SGP          {} calls · {} steps/call · {} valid on first try · {} auto-rebase saves\n\
             Seam checks  {}/{} need consolidation ({}) · {} signals per wave",
            score.unique_sessions,
            score.peak_concurrent_sessions,
            score.sessions_with_commits,
            na_ms(score.ttfc_p50_ms),
            na_ms(score.ttfc_p95_ms),
            score.clean_rebases,
            score.conflict_aborts,
            na_percent(score.clean_rebase_rate),
            score.mvcc_paths.fast_forward,
            score.mvcc_paths.orthogonal,
            score.mvcc_paths.revalidated,
            score.mvcc_paths.write_conflict,
            score.sibling_additions_reused,
            score.sibling_additions_shown,
            na_percent(score.sibling_reuse_rate),
            score.in_flight_overlap_warnings,
            na_count(score.written_symbols_p50),
            na_count(score.written_symbols_p95),
            na_decimal(score.commits_per_session, 1),
            score.sgp_calls,
            na_decimal(score.sgp_avg_steps, 1),
            na_percent(score.sgp_first_try_valid_rate),
            score.auto_rebase_saves,
            score.seam_waves_needing_consolidation,
            score.seam_waves_checked,
            na_percent(score.seam_smell_rate),
            na_decimal(score.seam_avg_signals, 1),
        );
    }
}

#[derive(Clone, Copy, Default)]
enum ManualWorkflow {
    #[default]
    None,
    Began,
    Committed,
}

#[cfg(test)]
mod tests {
    use super::{
        MetricEvent, StatsFilter, append_event, format_report, parse_duration_ms, percentile,
        read_events, rotated_path, summarize,
    };
    use serde_json::json;
    use std::fs;
    use std::io;
    use std::path::PathBuf;

    struct TempDir(PathBuf);

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn event(tool: &str, duration_ms: u64) -> MetricEvent {
        MetricEvent {
            ts_ms: 100,
            repo: "alpha".into(),
            session_id: "session-a".into(),
            agent_id: "agent-a".into(),
            client_name: None,
            tool: tool.into(),
            ok: true,
            duration_ms,
            request_bytes: 10,
            response_bytes: 20,
            truncated: false,
            error_code: None,
            branch: None,
            staged_symbols: None,
            test_command: None,
            test_passed: None,
            tool_profile: None,
            committed: None,
            written_symbols: None,
            sgp_steps: None,
            auto_rebase_retries: None,
            rebase_outcome: None,
            two_phase_path: None,
            sibling_additions_shown: None,
            sibling_additions_reused: None,
            in_flight_overlap_warnings: None,
            seam_signals_count: None,
            needs_consolidation: None,
        }
    }

    #[test]
    fn appends_private_lines_and_retains_one_rotation() -> io::Result<()> {
        let dir = std::env::temp_dir().join(format!("sace-telemetry-{}", std::process::id()));
        fs::create_dir(&dir)?;
        let tmp = TempDir(dir);
        let path = tmp.0.join("logs/agent-metrics.jsonl");
        assert!(read_events(&path)?.is_empty());
        let first = event("head", 1);
        let second = event("head", 2);
        append_event(&path, &first, u64::MAX)?;
        append_event(&path, &second, u64::MAX)?;
        assert_eq!(fs::read_to_string(&path)?.lines().count(), 2);
        let limit = fs::metadata(&path)?.len();
        append_event(&path, &event("head", 3), limit)?;
        assert_eq!(fs::read_to_string(rotated_path(&path))?.lines().count(), 2);
        assert_eq!(fs::read_to_string(&path)?.lines().count(), 1);
        let durations: Vec<_> = read_events(&path)?
            .into_iter()
            .map(|event| event.duration_ms)
            .collect();
        assert_eq!(durations, [1, 2, 3]);
        append_event(&path, &event("head", 4), 1)?;
        assert_eq!(read_events(&path)?.len(), 2);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            for file in [&path, &rotated_path(&path)] {
                assert_eq!(fs::metadata(file)?.permissions().mode() & 0o777, 0o600);
            }
        }
        Ok(())
    }

    #[test]
    fn parses_duration_units_and_rejects_invalid_values() {
        assert_eq!(parse_duration_ms("30m"), Some(1_800_000));
        assert_eq!(parse_duration_ms("24h"), Some(86_400_000));
        assert_eq!(parse_duration_ms("7d"), Some(604_800_000));
        for invalid in [
            "",
            "h",
            "-1h",
            "+1h",
            "1.5h",
            "1w",
            "2é",
            "18446744073709551615d",
        ] {
            assert_eq!(parse_duration_ms(invalid), None);
        }
    }

    #[test]
    fn uses_nearest_rank_percentiles() {
        let sorted: Vec<_> = (1..=20).collect();
        assert_eq!(percentile(&[], 95), None);
        assert_eq!(percentile(&[12], 95), Some(12));
        assert_eq!(percentile(&sorted, 50), Some(10));
        assert_eq!(percentile(&sorted, 95), Some(19));
    }

    #[test]
    fn combines_filters_and_reports_per_tool_totals() {
        let mut events = [
            event("head", 1),
            event("head", 3),
            event("head", 4),
            event("head", 8),
            event("commit", 7),
        ];
        events[0].ts_ms = 99;
        events[1].repo = "beta".into();
        events[2].agent_id = "agent-b".into();
        events[3].ok = false;
        events[3].truncated = true;
        events[3].error_code = Some("ToolError".into());
        let report = summarize(
            &events,
            StatsFilter {
                since_ms: Some(100),
                repo: Some("alpha"),
                agent: Some("agent-a"),
            },
        );
        assert_eq!(report.total_calls, 2);
        assert_eq!(report.ok_calls, 1);
        assert_eq!(report.failed_calls, 1);
        assert_eq!(report.total_commits, 1);
        assert!(
            report
                .calls_per_commit
                .is_some_and(|ratio| (ratio - 2.0).abs() < f64::EPSILON)
        );
        assert_eq!(report.total_response_bytes, 40);
        assert_eq!(report.truncated_calls, 1);
        assert_eq!(report.total_duration_ms, 15);
        assert_eq!(report.overall_p50_ms, Some(7));
        assert_eq!(report.overall_p95_ms, Some(8));
        assert_eq!(report.error_codes["ToolError"], 1);
        assert_eq!(report.tools["head"].failures, 1);
        assert!(format_report(&report).contains("ToolError"));
        assert!(report.friction_hints.is_empty());
    }

    #[test]
    fn stats_json_includes_coordination_scorecard() -> serde_json::Result<()> {
        let report = summarize(&[event("commit", 7)], StatsFilter::default());
        let json = serde_json::to_value(&report)?;
        assert_eq!(json["coordination"]["sessions_with_commits"], 1);
        assert!(format_report(&report).contains("Coordination scorecard"));
        Ok(())
    }

    #[test]
    fn summarizes_coordination_with_legacy_session_fallback() {
        let mut init = event("initialize", 1);
        init.ts_ms = 10;
        init.tool_profile = Some("sgp".into());
        let mut sgp = event("sgp", 20);
        sgp.ts_ms = 70;
        sgp.committed = Some(true);
        sgp.written_symbols = Some(3);
        sgp.sgp_steps = Some(4);
        sgp.auto_rebase_retries = Some(2);
        sgp.two_phase_path = Some("orthogonal".into());
        sgp.sibling_additions_shown = Some(4);
        sgp.sibling_additions_reused = Some(1);
        sgp.in_flight_overlap_warnings = Some(1);
        sgp.branch = Some("feature".into());
        let mut legacy_read = event("head", 1);
        legacy_read.ts_ms = 60;
        legacy_read.session_id = "a".repeat(64);
        legacy_read.branch = Some("feature".into());
        let mut legacy_commit = legacy_read.clone();
        legacy_commit.session_id = "a".repeat(crate::session_token::SESSION_TAG_LEN);
        legacy_commit.tool = "commit".into();
        legacy_commit.ts_ms = 200;
        legacy_commit.staged_symbols = Some(21);
        let mut other_branch = legacy_read.clone();
        other_branch.session_id = "session-c".into();
        other_branch.branch = Some("other".into());
        let mut clean = event("rebase_tx", 1);
        clean.rebase_outcome = Some("clean".into());
        let mut noop = clean.clone();
        noop.rebase_outcome = Some("noop".into());
        let mut conflict = event("sgp", 1);
        conflict.ok = false;
        conflict.committed = Some(false);
        conflict.sgp_steps = Some(2);
        conflict.error_code = Some("conflict".into());
        let mut invalid = conflict.clone();
        invalid.sgp_steps = Some(0);
        invalid.error_code = Some("invalid_op".into());
        let mut seam = event("diff_refs", 1);
        seam.needs_consolidation = Some(true);
        seam.seam_signals_count = Some(6);
        let mut clean_seam = seam.clone();
        clean_seam.needs_consolidation = Some(false);
        clean_seam.seam_signals_count = Some(0);
        let report = summarize(
            &[
                sgp,
                legacy_read,
                legacy_commit,
                other_branch,
                init,
                clean,
                noop,
                conflict,
                invalid,
                seam,
                clean_seam,
            ],
            StatsFilter::default(),
        );
        assert_eq!(report.total_commits, 2);
        let score = report.coordination;
        assert_eq!(score.unique_sessions, 3);
        assert_eq!(score.peak_concurrent_sessions, 2);
        assert_eq!(score.sessions_with_commits, 2);
        assert_eq!(
            (score.ttfc_p50_ms, score.ttfc_p95_ms),
            (Some(80), Some(141))
        );
        assert_eq!((score.clean_rebases, score.conflict_aborts), (1, 1));
        assert!(close(score.clean_rebase_rate, 0.75));
        assert_eq!(score.mvcc_paths.orthogonal, 1);
        assert_eq!(score.mvcc_paths.write_conflict, 1);
        assert_eq!(score.sibling_additions_shown, 4);
        assert_eq!(score.sibling_additions_reused, 1);
        assert!(close(score.sibling_reuse_rate, 0.25));
        assert_eq!(score.in_flight_overlap_warnings, 1);
        assert_eq!(
            (score.written_symbols_p50, score.written_symbols_p95),
            (Some(3), Some(21))
        );
        assert!(close(score.commits_per_session, 2.0 / 3.0));
        assert_eq!(score.sgp_calls, 3);
        assert!(close(score.sgp_avg_steps, 2.0));
        assert!(close(score.sgp_first_try_valid_rate, 2.0 / 3.0));
        assert_eq!(score.auto_rebase_saves, 2);
        assert_eq!(score.seam_waves_checked, 2);
        assert_eq!(score.seam_waves_needing_consolidation, 1);
        assert!(close(score.seam_smell_rate, 0.5));
        assert!(close(score.seam_avg_signals, 3.0));
    }

    fn close(value: Option<f64>, expected: f64) -> bool {
        value.is_some_and(|value| (value - expected).abs() < f64::EPSILON)
    }

    /// #264 / #253: a ratio or percentile over an empty denominator is undefined: `--json`
    /// emits `null` (never a fake `0` / `0.0` a consumer has to scrub) and the human report
    /// `n/a`, while every defined value stays a number.
    #[test]
    fn zero_denominator_ratios_are_null_in_json_and_na_for_humans() -> serde_json::Result<()> {
        let empty = summarize(&[], StatsFilter::default());
        let json = serde_json::to_value(&empty)?;
        for key in [
            "calls_per_commit",
            "avg_response_bytes",
            "overall_p50_ms",
            "overall_p95_ms",
        ] {
            assert_eq!(json[key], serde_json::Value::Null, "{key}");
        }
        let lookups = [
            "ttfc_p50_ms",
            "ttfc_p95_ms",
            "clean_rebase_rate",
            "sibling_reuse_rate",
            "written_symbols_p50",
            "written_symbols_p95",
            "commits_per_session",
            "sgp_avg_steps",
            "sgp_first_try_valid_rate",
            "seam_smell_rate",
            "seam_avg_signals",
        ];
        for key in lookups {
            assert_eq!(json["coordination"][key], serde_json::Value::Null, "{key}");
        }
        assert_eq!(json["total_commits"], json!(0));
        let human = format_report(&empty);
        assert!(
            human.contains("Commits    0 (n/a calls per commit)"),
            "{human}"
        );
        assert!(human.contains("First commit p50 n/a · p95 n/a"), "{human}");
        assert!(human.contains("conflict aborts · n/a clean"), "{human}");
        assert!(!human.contains("0.0%"), "{human}");

        // One session that read but never committed: calls are defined, commit ratios are not.
        let report = summarize(&[event("head", 4)], StatsFilter::default());
        let json = serde_json::to_value(&report)?;
        assert_eq!(json["calls_per_commit"], serde_json::Value::Null);
        assert_eq!(json["overall_p50_ms"], json!(4));
        assert_eq!(json["coordination"]["ttfc_p50_ms"], serde_json::Value::Null);
        assert_eq!(
            json["coordination"]["clean_rebase_rate"],
            serde_json::Value::Null
        );
        assert_eq!(json["coordination"]["commits_per_session"], json!(0.0));
        assert_eq!(json["tools"]["head"]["p50_ms"], json!(4));
        let human = format_report(&report);
        assert!(human.contains("p50 4 ms · p95 4 ms"), "{human}");
        assert!(human.contains("(n/a calls per commit)"), "{human}");
        Ok(())
    }

    #[test]
    fn friction_hints_use_session_profile_and_actual_commit_size() {
        let mut init = event("initialize", 1);
        init.tool_profile = Some("sgp".into());
        let begin = event("begin_tx", 1);
        let mut commit = event("commit", 1);
        commit.staged_symbols = Some(25);
        commit.written_symbols = Some(20);
        let mut oversized = event("sgp", 1);
        oversized.committed = Some(true);
        oversized.written_symbols = Some(21);
        let mut idle = init.clone();
        idle.session_id = "session-idle".into();
        let hints = summarize(
            &[init, begin, commit, oversized, idle],
            StatsFilter::default(),
        )
        .friction_hints;
        assert_eq!(hints.len(), 2);
        assert!(hints[0].contains("more than 20 symbols (1)"));
        assert!(hints[1].contains("zero commits"));
    }

    #[test]
    fn detects_all_friction_patterns_and_respects_thresholds() {
        let mut events = vec![
            event("read_symbol", 1),
            event("head", 1),
            event("read_symbol", 1),
            event("read_symbol", 1),
            event("begin_tx", 1),
            event("commit", 1),
            event("run_tests", 20),
            event("run_tests", 2),
        ];
        events[1].session_id = "session-b".into();
        events[3].truncated = true;
        events[5].ok = false;
        events[5].error_code = Some("StaleRead".into());
        events[6].test_command = Some("cargo".into());
        events[7].test_command = Some("node".into());
        let report = summarize(&events, StatsFilter::default());
        let hints = report.friction_hints;
        assert_eq!(hints.len(), 5);
        assert!(hints[0].contains("read_symbols"));
        assert!(hints[1].contains("78%") && hints[1].contains("cargo"));
        assert!(hints[2].contains("compact=true"));
        assert!(hints[3].contains("apply_edits"));
        assert!(hints[4].contains("disjoint symbol assignments"));

        events[1].session_id = "session-a".into();
        events.extend([event("apply_edits", 1), event("commit", 30)]);
        events.extend((0..4).map(|_| event("commit", 1)));
        assert!(
            summarize(&events, StatsFilter::default())
                .friction_hints
                .is_empty()
        );
    }

    #[test]
    fn extracts_only_metadata_from_requests_and_replies() -> serde_json::Result<()> {
        let params = json!({
            "name": "run_tests",
            "arguments": {
                "command": "/private/toolchain/cargo",
                "args": ["test", "secret-argument"],
                "ref": "feature/test",
            },
        });
        let response = json!({
            "ok": true,
            "result": {"passed": false, "truncated": true, "stdout": "secret-output"},
        });
        let reply = json!({"result": {"content": [{"text": response.to_string()}]}});
        let event = MetricEvent::start(50, "alpha", "signed-secret", "agent-a", &params, 200)
            .finish(&reply, Some(&response), 75);
        assert_eq!(event.duration_ms, 25);
        assert_eq!(event.branch.as_deref(), Some("feature/test"));
        assert_eq!(event.test_command.as_deref(), Some("cargo"));
        assert_eq!(event.test_passed, Some(false));
        assert!(event.truncated);
        let serialized = serde_json::to_string(&event)?;
        assert!(!serialized.contains("secret"));
        assert!(!serialized.contains("/private/"));

        let params = json!({"name": "apply_edits", "arguments": {"ops": [{}, {}]}});
        let response = json!({
            "ok": false,
            "result": {"code": "WriteConflict", "error": "secret-body"},
        });
        let event = MetricEvent::start(50, "alpha", "signed-secret", "agent-a", &params, 200)
            .finish(&json!({}), Some(&response), 51);
        assert_eq!(event.error_code.as_deref(), Some("WriteConflict"));
        assert_eq!(event.staged_symbols, Some(2));
        // The session is keyed by its non-secret 12-hex tag, never the signed token.
        assert_eq!(
            event.session_id,
            crate::session_token::session_tag("signed-secret")
        );
        assert_eq!(event.session_id.len(), 12);
        assert!(!serde_json::to_string(&event)?.contains("signed-secret"));
        Ok(())
    }

    #[test]
    fn extracts_sgp_commit_and_test_receipts() -> serde_json::Result<()> {
        let params = json!({
            "name": "sgp",
            "arguments": {
                "tx": {"ref": "feature/coordination", "auto_rebase": true},
                "steps": [
                    {"op": "edit", "target": "secret-symbol", "body": "secret-body"},
                    {"op": "test", "commands": [["/private/bin/cargo", "secret-argument"]]},
                    {"op": "commit"},
                ],
            },
        });
        let response = json!({
            "ok": true,
            "warnings": {
                "sibling_additions": [{"symbol_id": "secret-sibling"}],
                "branch_additions": [{"symbol_id": "secret-branch-symbol"}],
                "in_flight_overlap": [{"symbol_id": "secret-overlap"}],
                "sibling_additions_reused": 1,
            },
            "result": {
                "steps": [
                    {"op": "edit", "result": {"staged": true}},
                    {"op": "test", "result": {"passed": true, "stdout": "secret-output"}},
                    {"op": "commit", "result": {
                        "written_symbols": ["secret-symbol", "secret-sibling"],
                        "auto_rebase_retries": 2,
                        "two_phase": {"path": "revalidated"},
                    }},
                ],
            },
        });
        let event = MetricEvent::start(100, "alpha", "signed-token", "agent-a", &params, 20)
            .finish(&json!({}), Some(&response), 125);
        assert_eq!(event.tool, "sgp");
        assert_eq!(event.branch.as_deref(), Some("feature/coordination"));
        assert_eq!(event.committed, Some(true));
        assert_eq!(event.written_symbols, Some(2));
        assert_eq!(event.sgp_steps, Some(3));
        assert_eq!(event.auto_rebase_retries, Some(2));
        assert_eq!(event.two_phase_path.as_deref(), Some("revalidated"));
        assert_eq!(event.test_command.as_deref(), Some("cargo"));
        assert_eq!(event.test_passed, Some(true));
        assert_eq!(event.sibling_additions_shown, Some(2));
        assert_eq!(event.sibling_additions_reused, Some(1));
        assert_eq!(event.in_flight_overlap_warnings, Some(1));
        let encoded = serde_json::to_string(&event)?;
        assert!(!encoded.contains("secret"));
        assert!(!encoded.contains("/private/"));

        let response = json!({
            "ok": false,
            "result": {
                "steps": [{"op": "edit", "result": {"staged": true}}],
                "error": {"op": "test", "code": "test_failed", "detail": {"passed": false}},
            },
        });
        let event = MetricEvent::start(100, "alpha", "signed-token", "agent-a", &params, 20)
            .finish(&json!({}), Some(&response), 125);
        assert_eq!(event.sgp_steps, Some(2));
        assert_eq!(event.committed, Some(false));
        assert_eq!(event.test_passed, Some(false));
        assert_eq!(event.written_symbols, None);
        Ok(())
    }

    #[test]
    fn extracts_compound_tests_rebases_and_seams() {
        let measured = |tool, args, ok, result| {
            MetricEvent::start(
                100,
                "alpha",
                "signed-token",
                "agent-a",
                &json!({"name": tool, "arguments": args}),
                20,
            )
            .finish(&json!({}), Some(&json!({"ok": ok, "result": result})), 125)
        };
        let test = measured(
            "run_tests",
            json!({"commands": [["/private/bin/cargo", "test"], ["node", "test.mjs"]]}),
            true,
            json!({"passed": false}),
        );
        assert_eq!(test.test_command.as_deref(), Some("cargo"));
        assert_eq!(test.test_passed, Some(false));
        for (expected, ok, result) in [
            ("clean", true, json!({"base_changed": true})),
            ("noop", true, json!({"base_changed": false})),
            (
                "conflict",
                true,
                json!({"conflicting_containers": ["private-container"]}),
            ),
            (
                "conflict",
                false,
                json!({"error": "write conflict on private symbol"}),
            ),
        ] {
            assert_eq!(
                measured("rebase_tx", json!({}), ok, result)
                    .rebase_outcome
                    .as_deref(),
                Some(expected),
            );
        }
        let diff = measured(
            "diff_refs",
            json!({"seam_signals": true}),
            true,
            json!({"seam_signals": [{"symbol_id": "secret"}], "needs_consolidation": true}),
        );
        assert_eq!(diff.seam_signals_count, Some(1));
        assert_eq!(diff.needs_consolidation, Some(true));
        let export = measured(
            "export_pr",
            json!({}),
            true,
            json!({"consolidation": {"seam_signals": [], "signal_count": 12, "needs_consolidation": true}}),
        );
        assert_eq!(export.seam_signals_count, Some(12));
    }

    #[test]
    fn legacy_lines_without_session_or_client_name_still_parse() -> io::Result<()> {
        let dir =
            std::env::temp_dir().join(format!("sace-telemetry-legacy-{}", std::process::id()));
        fs::create_dir_all(&dir)?;
        let tmp = TempDir(dir);
        let path = tmp.0.join("agent-metrics.jsonl");
        let legacy_no_session = r#"{"ts_ms":1,"repo":"alpha","agent_id":"old","tool":"head","ok":true,"duration_ms":2,"request_bytes":3,"response_bytes":4,"truncated":false,"error_code":null,"branch":null,"staged_symbols":null,"test_command":null,"test_passed":null}"#;
        let legacy_full_hash = format!(
            r#"{{"ts_ms":2,"repo":"alpha","session_id":"{}","agent_id":"old","tool":"head","ok":true,"duration_ms":2,"request_bytes":3,"response_bytes":4,"truncated":false,"error_code":null,"branch":null,"staged_symbols":null,"test_command":null,"test_passed":null}}"#,
            "a".repeat(64)
        );
        fs::write(&path, format!("{legacy_no_session}\n{legacy_full_hash}\n"))?;
        let mut current = event("head", 5);
        current.client_name = Some("claude-code".into());
        append_event(&path, &current, u64::MAX)?;
        let events = read_events(&path)?;
        assert_eq!(events.len(), 3, "every legacy line still parses");
        assert_eq!(events[0].session_id, "");
        assert_eq!(events[0].client_name, None);
        assert_eq!(events[1].session_id.len(), 64);
        assert_eq!(events[2].client_name.as_deref(), Some("claude-code"));
        // An absent client name is omitted, keeping lines byte-compatible with older readers.
        let bare = serde_json::to_string(&event("head", 1))?;
        for field in [
            "client_name",
            "tool_profile",
            "committed",
            "written_symbols",
            "sgp_steps",
            "auto_rebase_retries",
            "rebase_outcome",
            "two_phase_path",
            "sibling_additions_shown",
            "sibling_additions_reused",
            "in_flight_overlap_warnings",
            "seam_signals_count",
            "needs_consolidation",
        ] {
            assert!(!bare.contains(field), "{field} should be omitted");
        }
        assert_eq!(events[0].committed, None);
        assert_eq!(events[1].sgp_steps, None);
        Ok(())
    }
}
