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
            branch: branch(tool, args),
            staged_symbols: matches!(tool, "stage_batch" | "apply_edits")
                .then(|| args["ops"].as_array().map(Vec::len))
                .flatten(),
            test_command: (tool == "run_tests")
                .then(|| test_program(&args["command"]))
                .flatten(),
            test_passed: None,
        }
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
        if self.tool == "run_tests" {
            self.test_passed = result["passed"].as_bool();
        }
        self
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
    if names.contains(name) {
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
    pub calls_per_commit: f64,
    pub total_response_bytes: usize,
    pub avg_response_bytes: f64,
    pub truncated_calls: usize,
    pub overall_p50_ms: u64,
    pub overall_p95_ms: u64,
    pub total_duration_ms: u64,
    pub tools: BTreeMap<String, ToolStats>,
    pub error_codes: BTreeMap<String, usize>,
    pub friction_hints: Vec<String>,
}

#[derive(Debug, Serialize)]
pub(crate) struct ToolStats {
    pub calls: usize,
    pub failures: usize,
    pub p50_ms: u64,
    pub p95_ms: u64,
    pub total_ms: u64,
    pub avg_response_bytes: f64,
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

/// Nearest-rank percentile of sorted samples (0 when there are no samples).
pub(crate) fn percentile(sorted: &[u64], percent: usize) -> u64 {
    let rank = sorted.len().saturating_mul(percent).div_ceil(100);
    sorted.get(rank.saturating_sub(1)).copied().unwrap_or(0)
}

#[expect(
    clippy::cast_precision_loss,
    reason = "scorecard averages are approximate"
)]
pub(crate) fn ratio(numerator: usize, denominator: usize) -> f64 {
    if denominator == 0 {
        0.0
    } else {
        numerator as f64 / denominator as f64
    }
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
        report.total_commits += usize::from(event.ok && is_commit(&event.tool));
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
    report.friction_hints = friction_hints(&events, &report);
    report
}

#[derive(Default)]
struct SessionWorkflow {
    read_streak: usize,
    began_tx: bool,
}

fn friction_hints(events: &[&MetricEvent], report: &StatsReport) -> Vec<String> {
    let mut hints = Vec::new();
    let mut sessions = BTreeMap::<&str, SessionWorkflow>::new();
    let mut read_bursts = 0;
    let mut manual_commit = false;
    let mut commit_attempts = 0_usize;
    let mut conflicts = 0;
    for event in events {
        let session = sessions.entry(&event.session_id).or_default();
        if event.tool == "read_symbol" {
            session.read_streak += 1;
            read_bursts += usize::from(session.read_streak == 3);
        } else {
            session.read_streak = 0;
        }
        session.began_tx |= event.tool == "begin_tx" && event.ok;
        manual_commit |= event.tool == "commit" && session.began_tx;
        if is_commit(&event.tool) {
            commit_attempts += 1;
            if matches!(
                event.error_code.as_deref(),
                Some("WriteConflict" | "StaleRead")
            ) {
                conflicts += 1;
            }
        }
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
    if manual_commit && !report.tools.contains_key("apply_edits") {
        hints.push("Try apply_edits to stage and commit in one call.".to_owned());
    }
    if commit_attempts > 0 && conflicts >= commit_attempts.saturating_mul(15).div_ceil(100) {
        hints.push(format!(
            "{conflicts}/{commit_attempts} commit attempts hit conflicts or stale reads. Try smaller slices or disjoint symbol assignments."
        ));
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
         Commits    {} ({:.1} calls per commit)\n\
         Responses  {} bytes ({:.0} average)\n\
         Latency    {} ms total · p50 {} ms · p95 {} ms",
        report.total_calls,
        report.ok_calls,
        report.failed_calls,
        report.truncated_calls,
        report.total_commits,
        report.calls_per_commit,
        report.total_response_bytes,
        report.avg_response_bytes,
        report.total_duration_ms,
        report.overall_p50_ms,
        report.overall_p95_ms,
    );
    if !report.tools.is_empty() {
        let _ = writeln!(
            out,
            "\n{:<23} {:>7} {:>7} {:>8} {:>8} {:>9} {:>9}",
            "Tool", "Calls", "Failed", "p50 ms", "p95 ms", "Total ms", "Avg bytes"
        );
        for (tool, stats) in &report.tools {
            let _ = writeln!(
                out,
                "{tool:<23} {:>7} {:>7} {:>8} {:>8} {:>9} {:>9.0}",
                stats.calls,
                stats.failures,
                stats.p50_ms,
                stats.p95_ms,
                stats.total_ms,
                stats.avg_response_bytes,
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
        assert_eq!(percentile(&[], 95), 0);
        assert_eq!(percentile(&[12], 95), 12);
        assert_eq!(percentile(&sorted, 50), 10);
        assert_eq!(percentile(&sorted, 95), 19);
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
        assert!((report.calls_per_commit - 2.0).abs() < f64::EPSILON);
        assert_eq!(report.total_response_bytes, 40);
        assert_eq!(report.truncated_calls, 1);
        assert_eq!(report.total_duration_ms, 15);
        assert_eq!(report.overall_p50_ms, 7);
        assert_eq!(report.overall_p95_ms, 8);
        assert_eq!(report.error_codes["ToolError"], 1);
        assert_eq!(report.tools["head"].failures, 1);
        assert!(format_report(&report).contains("ToolError"));
        assert!(report.friction_hints.is_empty());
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
        assert!(!bare.contains("client_name"));
        Ok(())
    }
}
