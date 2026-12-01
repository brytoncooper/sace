use crate::AppState;
use crate::auth::{AgentClaims, Role};
use crate::registry::{RepoEntry, TRACKING_REF};
use crate::rest::{RestError, authorize};
use crate::scheduler::JobLane;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use sace_engine::{ObjectStore, StoreError};
use sace_store_sqlite::SqliteStore;
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Mutex, PoisonError};
use std::time::Instant;

const TARGET_REF: &str = "main";

/// Shared across router clones. Keep only the latest graph summary for each registered repo.
pub(crate) struct StatusRuntime {
    started: Instant,
    graphs: Mutex<BTreeMap<String, (GraphKey, GraphStatus)>>,
    conflicts: Mutex<BTreeMap<String, (String, usize)>>,
}

impl StatusRuntime {
    #[expect(
        clippy::disallowed_methods,
        reason = "server uptime telemetry is non-replayed live observability"
    )]
    pub(crate) fn new() -> Self {
        Self {
            started: Instant::now(),
            graphs: Mutex::default(),
            conflicts: Mutex::default(),
        }
    }

    pub(crate) fn record_git_conflicts(&self, repo: &str, tracking: &str, count: usize) {
        let mut conflicts = self
            .conflicts
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if count == 0 {
            conflicts.remove(repo);
        } else {
            conflicts.insert(repo.to_owned(), (tracking.to_owned(), count));
        }
    }

    fn conflict_count(&self, repo: &str, tracking: &str) -> Option<usize> {
        self.conflicts
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(repo)
            .filter(|(head, _)| head == tracking)
            .map(|(_, count)| *count)
    }

    fn retain_registered(&self, entries: &[RepoEntry]) {
        let registered = |repo: &String| {
            entries
                .binary_search_by(|entry| entry.repo_id.cmp(repo))
                .is_ok()
        };
        self.graphs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|repo, _| registered(repo));
        self.conflicts
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|repo, _| registered(repo));
    }

    fn repo_graph(
        &self,
        entry: &RepoEntry,
        store: &SqliteStore,
    ) -> Result<GraphStatus, StoreError> {
        let key = GraphKey {
            db_path: entry.db_path.clone(),
            target: store.status_ref_head(TARGET_REF)?,
            tracking: store.status_ref_head(TRACKING_REF)?,
        };
        let cached = self
            .graphs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&entry.repo_id)
            .filter(|(previous, _)| previous == &key)
            .map(|(_, graph)| graph.clone());
        if let Some(graph) = cached {
            return Ok(graph);
        }
        let graph = graph_status(store, &key)?;
        self.graphs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(entry.repo_id.clone(), (key, graph.clone()));
        Ok(graph)
    }
}

#[derive(PartialEq, Eq)]
struct GraphKey {
    db_path: PathBuf,
    target: Option<String>,
    tracking: Option<String>,
}

#[derive(Clone, Default)]
struct GraphStatus {
    symbol_count: u64,
    container_count: usize,
    last_commit: Option<CommitStatus>,
    ahead: Option<usize>,
    behind: Option<usize>,
}

#[derive(Clone, Serialize)]
struct CommitStatus {
    commit_id: String,
    timestamp_ms: Option<u64>,
    agent_id: String,
    message: Option<String>,
}

fn graph_status(store: &SqliteStore, key: &GraphKey) -> Result<GraphStatus, StoreError> {
    let Some(target) = key.target.as_deref() else {
        return Ok(GraphStatus::default());
    };
    let commit = store.get_commit(target)?;
    let mut graph = GraphStatus {
        symbol_count: store.status_symbol_count(&commit.snapshot_id)?,
        container_count: store.container_count_in_snapshot(&commit.snapshot_id)?,
        last_commit: Some(CommitStatus {
            commit_id: commit.commit_id,
            timestamp_ms: commit.timestamp_ms,
            agent_id: commit.agent_id,
            message: commit.message,
        }),
        ..GraphStatus::default()
    };
    if let Some(tracking) = key.tracking.as_deref() {
        if target == tracking {
            graph.ahead = Some(0);
            graph.behind = Some(0);
        } else {
            let local = store.ancestors(target)?;
            let upstream = store.ancestors(tracking)?;
            graph.ahead = Some(local.difference(&upstream).count());
            graph.behind = Some(upstream.difference(&local).count());
        }
    }
    Ok(graph)
}

fn sync_state(
    ahead: Option<usize>,
    behind: Option<usize>,
    conflicts: Option<usize>,
) -> &'static str {
    match (ahead, behind, conflicts) {
        (_, Some(behind), Some(count)) if behind > 0 && count > 0 => "conflict",
        (Some(0), Some(0), _) => "up_to_date",
        (Some(0), Some(_), _) => "behind",
        (Some(_), Some(0), _) => "ahead",
        (Some(_), Some(_), _) => "diverged",
        _ => "untracked",
    }
}

fn repo_status(
    state: &AppState,
    entry: &RepoEntry,
    live_adapters: Option<Vec<(String, &'static str)>>,
    now_ms: u64,
) -> Value {
    let (db_bytes, db_missing) = match std::fs::metadata(&entry.db_path) {
        Ok(meta) => (Some(meta.len()), false),
        Err(err) => (None, err.kind() == std::io::ErrorKind::NotFound),
    };
    let mut wal_path = entry.db_path.as_os_str().to_owned();
    wal_path.push("-wal");
    let wal_bytes = match std::fs::metadata(wal_path) {
        Ok(meta) => Some(meta.len()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Some(0),
        Err(_) => None,
    };
    let (db_health, graph, leases, git_sync) = match SqliteStore::open_status_reader(&entry.db_path)
    {
        Ok(store) => {
            let graph = state.status.repo_graph(entry, &store);
            let leases = store.status_live_leases(now_ms).ok();
            let git_sync = graph.as_ref().map_or_else(
                |_| json!({"state": "unavailable"}),
                |graph| git_sync_status(state, entry, &store, graph),
            );
            let health = if graph.is_ok() && leases.is_some() {
                "healthy"
            } else {
                "unavailable"
            };
            (health, graph.ok(), leases, git_sync)
        }
        Err(_) if db_missing => (
            "uninitialized",
            None,
            Some(0),
            json!({"state": "untracked"}),
        ),
        Err(_) => ("unavailable", None, None, json!({"state": "unavailable"})),
    };
    json!({
        "repo_id": entry.repo_id,
        "db_health": db_health,
        "db_bytes": db_bytes,
        "wal_bytes": wal_bytes,
        "symbol_count": graph.as_ref().map(|value| value.symbol_count),
        "container_count": graph.as_ref().map(|value| value.container_count),
        "last_commit": graph.as_ref().and_then(|value| value.last_commit.as_ref()),
        "active_leases": leases,
        "adapters": adapter_status(state, entry, live_adapters),
        "git_sync": git_sync,
    })
}

fn adapter_status(
    state: &AppState,
    entry: &RepoEntry,
    live_adapters: Option<Vec<(String, &'static str)>>,
) -> Vec<Value> {
    let adapters = live_adapters.unwrap_or_else(|| {
        let specs = if entry.adapters.is_empty() {
            &state.registry.config().default_adapters
        } else {
            &entry.adapters
        };
        specs
            .iter()
            .map(|(language, _)| (language.clone(), "idle"))
            .collect()
    });
    adapters
        .into_iter()
        .map(|(language, health)| json!({ "language": language, "health": health }))
        .collect()
}

fn git_sync_status(
    state: &AppState,
    entry: &RepoEntry,
    store: &SqliteStore,
    graph: &GraphStatus,
) -> Value {
    let git_sha = store
        .get_git_ref_cursor(TRACKING_REF)
        .ok()
        .flatten()
        .map(|(sha, _)| sha);
    let auto_sync = crate::auto_sync::status(entry);
    let background_conflicts = auto_sync
        .as_ref()
        .map(|status| &status["last"])
        .filter(|last| last["git_sha"].as_str() == git_sha.as_deref())
        .and_then(|last| last["conflicts"].as_array())
        .map(Vec::len);
    let conflicts = store
        .status_ref_head(TRACKING_REF)
        .ok()
        .flatten()
        .and_then(|tracking| state.status.conflict_count(&entry.repo_id, &tracking))
        .or(background_conflicts)
        .filter(|_| graph.behind.is_some_and(|behind| behind > 0));
    json!({
        "state": sync_state(graph.ahead, graph.behind, conflicts),
        "tracking_ref": TRACKING_REF,
        "last_synced_git_sha": git_sha,
        "auto_sync_interval_seconds": auto_sync.as_ref().and_then(|status| status["interval_secs"].as_u64()),
        "auto_sync_last_attempt_ms": auto_sync.as_ref().and_then(|status| status["last"]["last_attempt_ms"].as_u64()),
        "auto_sync_outcome": auto_sync.as_ref().and_then(|status| status["last"]["outcome"].as_str()),
        "ahead": graph.ahead,
        "behind": graph.behind,
        "conflicts": conflicts,
    })
}

fn status_snapshot(state: &AppState, claims: Option<&AgentClaims>) -> Value {
    let now_ms = state.clock.now_ms();
    let metrics = &state.metrics;
    metrics.refresh_process_sample(now_ms);
    let rss = metrics.process_rss_bytes_gauge.load(Ordering::Relaxed);
    let entries = state.registry.list();
    state.status.retain_registered(&entries);
    let allowed = |id: &str| claims.is_none_or(|agent| agent.can_access(id, Role::Read));
    let mut adapters = BTreeMap::new();
    let mut queue_depth = 0;
    let mut active_workers = 0;
    let mut worker_capacity = 0;
    for handle in state.registry.open_repo_handles_snapshot() {
        if !allowed(handle.repo_id()) {
            continue;
        }
        adapters.insert(handle.repo_id().to_owned(), handle.adapter_health());
        let pool = handle.compiler_pool();
        queue_depth += pool.queued();
        active_workers += pool.max_workers().saturating_sub(pool.idle_workers());
        worker_capacity += pool.max_workers();
    }
    let repos: Vec<_> = entries
        .iter()
        .filter(|entry| allowed(&entry.repo_id))
        .map(|entry| repo_status(state, entry, adapters.remove(&entry.repo_id), now_ms))
        .collect();
    let leases: u64 = repos
        .iter()
        .filter_map(|repo| repo["active_leases"].as_u64())
        .sum();
    let degraded = repos.iter().any(|repo| repo["db_health"] == "unavailable");
    let scheduler = &state.registry.config().scheduler;
    let memory = scheduler.snapshot();
    let lanes: Vec<_> = JobLane::ALL
        .into_iter()
        .map(|lane| {
            json!({
                "name": lane.name(),
                "admitted": scheduler.admitted_total(lane),
                "rejected": scheduler.rejected_total(lane),
            })
        })
        .collect();
    json!({
        "ok": true,
        "health": if degraded { "degraded" } else { "healthy" },
        "sampled_at_ms": now_ms,
        "uptime_seconds": state.status.started.elapsed().as_secs(),
        "process": {
            "rss_bytes": (rss > 0).then_some(rss),
            "cpu_micros_total": (rss > 0).then(|| metrics.process_cpu_micros_total.load(Ordering::Relaxed)),
        },
        "memory_budget": {
            "used_mib": memory.used_mb,
            "effective_mib": memory.effective_budget_mb,
            "limit_mib": memory.static_budget_mb,
            "pressure": memory.level.name(),
            "active_heavy_jobs": memory.active_heavy_jobs,
            "fast_ast_active": memory.fast_active,
            "free_compile_slots": memory.free_compile_slots,
            "compile_slots": memory.compile_slots,
            "lanes": lanes,
        },
        "compiler": { "queue_depth": queue_depth, "active_workers": active_workers, "worker_capacity": worker_capacity },
        "transactions": { "active": leases, "leases": leases, "complete": !degraded },
        "commits": {
            "total": metrics.commits_total.load(Ordering::Relaxed),
            "latency_count": metrics.commit_duration_ms.count(),
            "latency_sum_ms": metrics.commit_duration_ms.sum_ms(),
        },
        "repos": repos,
    })
}

fn is_loopback_bind(address: &str) -> bool {
    address
        .parse::<SocketAddr>()
        .is_ok_and(|address| address.ip().is_loopback())
}

async fn status(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let requires_token =
        !is_loopback_bind(&state.config.bind_addr) || headers.contains_key(header::AUTHORIZATION);
    let claims = if requires_token {
        authorize(&state, &headers, Role::Read, None).map(Some)
    } else {
        Ok(None)
    };
    let mut response = match claims {
        Err(error) => error.into_response(),
        Ok(claims) => {
            match tokio::task::spawn_blocking(move || status_snapshot(&state, claims.as_ref()))
                .await
            {
                Ok(snapshot) => Json(snapshot).into_response(),
                Err(_) => RestError::internal("status collection failed").into_response(),
            }
        }
    };
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

pub(crate) fn routes() -> Router<AppState> {
    Router::new()
        .route("/v1/status", get(status))
        .route("/", get(dashboard))
        .route("/ui", get(dashboard))
}

// If the script changes, update its SHA-256 in dashboard's content security policy.
const DASHBOARD_HTML: &str = r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>SACE status</title>
<style>
:root {
  color-scheme: light dark;
  --bg: #f3f5fa; --surface: #fff; --fg: #19223a; --muted: #52617b;
  --line: #dce2ed; --accent: #3657ca; --good: #137849; --warn: #8b4b0a; --bad: #ad253d;
}
@media (prefers-color-scheme: dark) {
  :root {
    --bg: #101524; --surface: #181f31; --fg: #ebeffa; --muted: #a3b0ca;
    --line: #303b53; --accent: #9aaeff; --good: #69d9a0; --warn: #ffbd76; --bad: #ff9aad;
  }
}
* { box-sizing: border-box; }
[hidden] { display: none !important; }
body {
  margin: 0; background: var(--bg); color: var(--fg);
  font: 0.94rem/1.5 system-ui, sans-serif; font-variant-numeric: tabular-nums;
}
main { max-width: 80rem; margin: auto; padding: clamp(1rem, 4vw, 3.5rem); }
header, .section-head, .repo-top, .toolbar {
  display: flex; flex-wrap: wrap; align-items: center; gap: .65rem 1rem;
}
header, .section-head, .repo-top { justify-content: space-between; }
header { padding-bottom: 1.5rem; border-bottom: 1px solid var(--line); }
h1, h2, h3, p { margin: 0; }
h1 { font-size: clamp(1.9rem, 4vw, 3rem); letter-spacing: -.055em; line-height: 1.1; }
h2 { font-size: 1.3rem; letter-spacing: -.025em; }
h3 { font-size: 1rem; overflow-wrap: anywhere; }
section { margin-top: 1.7rem; }
.section-head { margin-bottom: .7rem; }
.muted, small { color: var(--muted); }
.grid { display: grid; gap: .8rem; grid-template-columns: repeat(auto-fit, minmax(min(100%, 13rem), 1fr)); }
.repos { grid-template-columns: repeat(auto-fit, minmax(min(100%, 19rem), 1fr)); }
.panel {
  min-width: 0; padding: 1rem 1.15rem; background: var(--surface);
  border: 1px solid var(--line); border-radius: .85rem;
}
.metric { display: block; font-size: 1.65rem; font-weight: 650; line-height: 1.35; letter-spacing: -.04em; }
.pill {
  display: inline-flex; align-items: center; gap: .35rem; color: var(--muted);
  border: 1px solid var(--line); border-radius: 2rem; padding: .12rem .52rem;
  font-size: .79rem; font-weight: 600;
}
.pill::before { content: ""; width: .45rem; height: .45rem; border-radius: 50%; background: currentColor; }
.pill[data-tone="good"] { color: var(--good); }
.pill[data-tone="warn"] { color: var(--warn); }
.pill[data-tone="bad"] { color: var(--bad); }
button, input, select {
  font: inherit; background: var(--surface); color: var(--fg); border: 1px solid var(--line);
  border-radius: .45rem; padding: .38rem .6rem; min-width: 0; max-width: 100%;
}
button { cursor: pointer; font-weight: 600; color: var(--accent); }
button:hover { border-color: var(--accent); }
input { width: min(25rem, 100%); }
form { margin: 1rem 0; }
progress { width: 100%; height: .65rem; margin: .35rem 0; accent-color: var(--accent); }
.lanes, .adapters { display: flex; flex-wrap: wrap; gap: .45rem .75rem; }
.lanes { margin-top: .8rem; }
dl { display: grid; grid-template-columns: auto 1fr; gap: .15rem .75rem; margin: .8rem 0; }
dt { color: var(--muted); }
dd { margin: 0; overflow-wrap: anywhere; }
code { font: .86em ui-monospace, monospace; }
ol { list-style: none; margin: 0; padding: 0; }
li + li { border-top: 1px solid var(--line); }
li { padding: .55rem 0; overflow-wrap: anywhere; }
.commit-diff > summary { cursor: pointer; color: var(--accent); font-weight: 600; }
.diff-drawer { min-width: 0; padding: .55rem .75rem; margin: .5rem 0; border-left: 2px solid var(--line); }
.diff-group + .diff-group { margin-top: .65rem; }
.diff-heading { display: flex; flex-wrap: wrap; align-items: center; gap: .3rem .6rem; }
.diff-code {
  max-width: 100%; overflow: auto; padding: .5rem 0; margin: .35rem 0 0;
  border: 1px solid var(--line); border-radius: .4rem; font: .81rem/1.5 ui-monospace, monospace;
}
.diff-code > span { display: block; min-width: max-content; padding: 0 .65rem; }
.diff-add { color: var(--good); background: color-mix(in srgb, var(--good) 9%, var(--surface)); }
.diff-delete { color: var(--bad); background: color-mix(in srgb, var(--bad) 9%, var(--surface)); }
.diff-hunk { color: var(--accent); }
.diff-meta { color: var(--muted); }
</style>
</head>
<body>
<main>
  <header>
    <h1>SACE status</h1>
    <div class="toolbar">
      <span id="heartbeat" class="pill" role="status">Connecting</span>
      <button id="token-button" type="button">Use a token</button>
    </div>
  </header>
  <form id="auth" class="panel" hidden>
    <label for="token">Bearer token</label>
    <div class="toolbar">
      <input id="token" type="password" autocomplete="off" spellcheck="false" required>
      <button type="submit">Connect</button>
      <button id="clear-token" type="button" hidden>Clear token</button>
    </div>
    <small id="auth-message" role="status">The token is stored for this tab.</small>
  </form>
  <div id="details" hidden>
    <section aria-labelledby="load-heading">
      <div class="section-head"><h2 id="load-heading">Server load</h2><small id="uptime"></small></div>
      <div class="grid">
        <div class="panel"><h3>Process CPU</h3><span id="cpu" class="metric">—</span><small>100% per logical core</small></div>
        <div class="panel"><h3>Process RAM</h3><span id="ram" class="metric">—</span><small>Resident memory</small></div>
        <div class="panel"><h3>Compiler</h3><span id="workers" class="metric">—</span><small id="queue"></small></div>
        <div class="panel"><h3>Transactions</h3><span id="transactions" class="metric">—</span><small id="leases"></small></div>
        <div class="panel"><h3>Commits / min</h3><span id="throughput" class="metric">—</span><small id="latency">Recent latency —</small></div>
      </div>
    </section>
    <section class="panel" aria-labelledby="budget-heading">
      <div class="section-head"><h2 id="budget-heading">Memory budget</h2><span id="pressure" class="pill"></span></div>
      <p id="budget"></p>
      <progress id="budget-bar" aria-label="Reserved memory versus effective budget"></progress>
      <div class="lanes" id="lanes"></div>
    </section>
    <section aria-labelledby="repos-heading">
      <div class="section-head"><h2 id="repos-heading">Repositories</h2><small id="repo-count"></small></div>
      <div id="repos" class="grid repos"></div>
    </section>
    <section class="panel" aria-labelledby="activity-heading">
      <div class="section-head">
        <h2 id="activity-heading">Live activity</h2>
        <div class="toolbar">
          <label for="activity-repo">Repository</label>
          <select id="activity-repo"></select>
        </div>
      </div>
      <p id="activity-status" class="muted" role="status"></p>
      <ol id="activity"></ol>
    </section>
  </div>
</main>
<script>
"use strict";
const find = id => document.getElementById(id);
const number = new Intl.NumberFormat(undefined, { maximumFractionDigits: 1 });
const formatted = value => value == null ? "—" : number.format(value);
const shortId = value => value ? value.slice(0, 12) : "—";
const sessionKey = "sace.status.bearer";
const activityRepo = find("activity-repo");
let token = "";
try { token = sessionStorage.getItem(sessionKey) || ""; } catch {}
let pollTimer;
let pollController;
let streamController;
let streamedRepo;
let previous;
let lastEventId;

function element(tag, text, className) {
  const node = document.createElement(tag);
  node.textContent = text;
  if (className) node.className = className;
  return node;
}

function setText(id, text) { find(id).textContent = text; }

function bytes(value) {
  if (value == null) return "—";
  const units = ["B", "KiB", "MiB", "GiB", "TiB"];
  let index = 0;
  while (value >= 1024 && index < units.length - 1) {
    value /= 1024;
    index++;
  }
  return formatted(value) + " " + units[index];
}

function badge(id, label, tone) {
  const node = find(id);
  node.textContent = label;
  node.dataset.tone = tone;
}

function pill(label, tone) {
  const node = element("span", label, "pill");
  node.dataset.tone = tone;
  return node;
}

function fields(list, pairs) {
  for (const [name, value] of pairs) list.append(element("dt", name), element("dd", value));
}

function repoCard(repo) {
  const card = element("article", "", "panel");
  const top = element("div", "", "repo-top");
  const health = repo.db_health;
  top.append(element("h3", repo.repo_id), pill(
    health === "healthy" ? "DB healthy" : "DB " + health,
    health === "healthy" ? "good" : health === "unavailable" ? "bad" : ""
  ));
  const sync = repo.git_sync;
  const counts = element("dl", "");
  fields(counts, [
    ["Symbols", formatted(repo.symbol_count)],
    ["Containers", formatted(repo.container_count)],
    ["SQLite / WAL", bytes(repo.db_bytes) + " / " + bytes(repo.wal_bytes)],
    ["Last commit", shortId(repo.last_commit?.commit_id)],
    ["Git cursor", shortId(sync.last_synced_git_sha)],
    ["Ahead / behind", formatted(sync.ahead) + " / " + formatted(sync.behind)]
  ]);
  const adapters = element("div", "", "adapters");
  for (const adapter of repo.adapters) {
    adapters.append(pill(adapter.language + " · " + adapter.health,
      adapter.health === "healthy" ? "good" : adapter.health === "respawning" ? "warn" : ""));
  }
  const gitLabel = sync.state === "conflict"
    ? "Git · " + formatted(sync.conflicts) + " conflicts"
    : "Git · " + sync.state.replaceAll("_", " ");
  const gitTone = sync.state === "conflict" ? "bad"
    : ["ahead", "behind", "diverged"].includes(sync.state) ? "warn"
    : sync.state === "up_to_date" ? "good" : "";
  card.append(top, counts, pill(gitLabel, gitTone));
  if (adapters.childElementCount) {
    const adapterDetails = element("dl", "");
    const label = element("dt", "Adapters");
    const value = element("dd", "");
    value.append(adapters);
    adapterDetails.append(label, value);
    card.append(adapterDetails);
  }
  return card;
}

function render(status) {
  const elapsed = previous && status.sampled_at_ms - previous.sampled_at_ms;
  const currentCpu = status.process.cpu_micros_total;
  const previousCpu = previous?.process.cpu_micros_total;
  const cpu = elapsed > 0 && currentCpu != null && previousCpu != null && currentCpu >= previousCpu
    ? (currentCpu - previousCpu) / (elapsed * 10) : null;
  const commits = previous && status.commits.total - previous.commits.total;
  const latencyCount = previous && status.commits.latency_count - previous.commits.latency_count;
  const latencySum = previous && status.commits.latency_sum_ms - previous.commits.latency_sum_ms;
  previous = status;
  const healthy = status.health === "healthy";
  badge("heartbeat", healthy ? "Healthy" : "Degraded", healthy ? "good" : "warn");
  const minutes = Math.floor(status.uptime_seconds / 60);
  setText("uptime", "Uptime " + Math.floor(minutes / 60) + "h " + minutes % 60 + "m");
  setText("cpu", cpu == null ? "—" : formatted(cpu) + "%");
  setText("ram", bytes(status.process.rss_bytes));
  setText("workers", formatted(status.compiler.active_workers) + " / " + formatted(status.compiler.worker_capacity));
  setText("queue", formatted(status.compiler.queue_depth) + " waiting");
  setText("transactions", formatted(status.transactions.active));
  setText("leases", formatted(status.transactions.leases) + " live leases" + (status.transactions.complete ? "" : " · partial"));
  setText("throughput", formatted(elapsed > 0 && commits >= 0 ? commits * 60000 / elapsed : null));
  setText("latency", "Recent avg " + (latencyCount > 0 && latencySum >= 0 ? formatted(latencySum / latencyCount) + " ms" : "—"));

  const memory = status.memory_budget;
  badge("pressure", memory.pressure, { green: "good", yellow: "warn", red: "bad" }[memory.pressure]);
  setText("budget", formatted(memory.used_mib) + " / " + formatted(memory.effective_mib) +
    " MiB reserved · " + formatted(memory.limit_mib) + " MiB limit");
  find("budget-bar").max = Math.max(1, memory.effective_mib);
  find("budget-bar").value = memory.used_mib;
  find("lanes").replaceChildren(...memory.lanes.map(lane => element("small",
    lane.name.replaceAll("_", " ") + " · " + formatted(lane.admitted) + " admitted · " +
    formatted(lane.rejected) + " rejected")));
  setText("repo-count", formatted(status.repos.length) + " registered");
  find("repos").replaceChildren(...status.repos.map(repoCard));
  find("details").hidden = false;

  const ids = status.repos.map(repo => repo.repo_id);
  const current = activityRepo.value;
  if (Array.from(activityRepo.options).map(option => option.value).join(",") !== ids.join(",")) {
    activityRepo.replaceChildren(...ids.map(id => new Option(id, id)));
    if (ids.includes(current)) activityRepo.value = current;
  }
  activityRepo.disabled = ids.length === 0;
  connectActivity();
}

function headers() {
  return token ? { Authorization: "Bearer " + token } : {};
}

function diffGroup(entry) {
  const group = element("div", "", "diff-group");
  const heading = element("div", "", "diff-heading");
  heading.append(element("strong", entry.name || "Imports"), element("code", entry.path || "—", "muted"));
  if (entry.contract_changed) {
    const badge = element("span", "[CONTRACT CHANGED]", "pill");
    badge.dataset.tone = "warn";
    heading.append(badge);
  }
  group.append(heading);
  if (!entry.diff) return group;
  const code = element("pre", "", "diff-code");
  const lines = entry.diff.replace(/\n$/, "").split("\n");
  for (const [index, line] of lines.entries()) {
    let style;
    if (index < 2 || line.startsWith("\\")) style = "diff-meta";
    else if (line.startsWith("@@")) style = "diff-hunk";
    else if (line.startsWith("+")) style = "diff-add";
    else if (line.startsWith("-")) style = "diff-delete";
    code.append(element("span", line, style));
  }
  group.append(code);
  return group;
}

async function loadDiff(repo, commit, drawer) {
  drawer.textContent = "Loading commit diff…";
  try {
    const url = "/v1/repos/" + encodeURIComponent(repo) + "/diff?commit=" + encodeURIComponent(commit);
    const response = await fetch(url, { headers: headers(), cache: "no-store", redirect: "error" });
    if (!response.ok) throw new Error("Diff unavailable");
    const { result } = await response.json();
    drawer.replaceChildren();
    for (const entry of [...result.symbols, ...result.imports]) drawer.append(diffGroup(entry));
    if (result.truncated) {
      drawer.append(element("p", "Diff truncated. Filter by path in the CLI to see more.", "muted"));
    } else if (!drawer.childElementCount) {
      drawer.textContent = "No symbol or import changes.";
    }
    return true;
  } catch {
    drawer.textContent = "Could not load the diff. Close and reopen to retry.";
    return false;
  }
}

function addActivity(text, repo, commit) {
  const list = find("activity");
  const row = element("li", "");
  if (commit) {
    const details = element("details", "", "commit-diff");
    const drawer = element("div", "", "diff-drawer");
    drawer.setAttribute("aria-live", "polite");
    details.append(element("summary", text), drawer);
    let loading = false;
    let loaded = false;
    details.addEventListener("toggle", async () => {
      if (!details.open || loading || loaded) return;
      loading = true;
      loaded = await loadDiff(repo, commit, drawer);
      loading = false;
    });
    row.append(details);
  } else {
    row.textContent = text;
  }
  list.prepend(row);
  if (list.childElementCount > 40) list.lastElementChild.remove();
}

async function readEvents(response, signal) {
  let buffer = "";
  let eventType = "";
  let eventId = "";
  let data = [];
  const reader = response.body.pipeThrough(new TextDecoderStream()).getReader();
  try {
    while (!signal.aborted) {
      const { done, value } = await reader.read();
      if (done || signal.aborted) return;
      buffer += value;
      const lines = buffer.split(/\r?\n/);
      buffer = lines.pop();
      for (const line of lines) {
        if (line === "") {
          if (data.length) {
            const event = JSON.parse(data.join("\n"));
            if (eventType === "overflow") {
              addActivity("Some earlier events are no longer available.");
              lastEventId = undefined;
            } else {
              if (eventId) lastEventId = eventId;
              const kind = eventType === "contract_stale" ? "Contract stale" : "Commit";
              addActivity(kind + " · " + shortId(event.commit_id) + " · " +
                event.agent_id + " · " + formatted(event.changed_symbols.length) + " symbols",
                streamedRepo, eventType === "commit" ? event.commit_id : undefined);
            }
          }
          eventType = "";
          eventId = "";
          data = [];
        } else if (line.startsWith("event:")) {
          eventType = line.slice(6).trimStart();
        } else if (line.startsWith("id:")) {
          eventId = line.slice(3).trimStart();
        } else if (line.startsWith("data:")) {
          data.push(line.slice(5).replace(/^ /, ""));
        }
      }
    }
  } finally {
    await reader.cancel().catch(() => {});
  }
}

async function stream(repo, controller) {
  const signal = controller.signal;
  try {
    const requestHeaders = { ...headers(), Accept: "text/event-stream" };
    if (lastEventId) requestHeaders["Last-Event-ID"] = lastEventId;
    const response = await fetch("/v1/repos/" + encodeURIComponent(repo) + "/events", {
      headers: requestHeaders, signal, cache: "no-store", redirect: "error"
    });
    if (signal.aborted) return;
    if (!response.ok || !response.body) throw new Error("Stream unavailable");
    setText("activity-status", "Listening for activity");
    await readEvents(response, signal);
  } catch {
    // The next successful status poll reconnects with the last delivered event ID.
  } finally {
    if (streamController === controller) {
      streamController = undefined;
      setText("activity-status", "Reconnecting");
    }
  }
}

function stopActivity() {
  streamController?.abort();
  streamController = undefined;
  streamedRepo = undefined;
  lastEventId = undefined;
  find("activity").replaceChildren();
}

function connectActivity() {
  const repo = activityRepo.value;
  if (repo !== streamedRepo) {
    stopActivity();
    streamedRepo = repo;
  }
  if (!token || !repo) {
    setText("activity-status", repo ? "Use a Bearer token to stream events." : "No repositories to stream.");
    return;
  }
  if (streamController) return;
  setText("activity-status", "Connecting to events");
  streamController = new AbortController();
  void stream(repo, streamController);
}

async function poll() {
  const controller = new AbortController();
  pollController = controller;
  const timeout = setTimeout(() => controller.abort(), 10000);
  try {
    const response = await fetch("/v1/status", {
      headers: headers(), signal: controller.signal, cache: "no-store", redirect: "error"
    });
    if (pollController !== controller) return;
    if (response.status === 401) {
      const message = token ? "That token could not be verified." : "Enter a Bearer token to view status.";
      setToken("");
      badge("heartbeat", "Token required", "warn");
      find("auth").hidden = false;
      setText("auth-message", message);
      find("token").focus();
      return;
    }
    if (!response.ok) throw new Error("Status unavailable");
    const snapshot = await response.json();
    if (pollController === controller) render(snapshot);
  } catch {
    if (pollController === controller) badge("heartbeat", "Status unavailable", "bad");
  } finally {
    clearTimeout(timeout);
    if (pollController === controller) pollTimer = setTimeout(poll, 2000);
  }
}

function setToken(value) {
  token = value;
  try {
    if (value) sessionStorage.setItem(sessionKey, value);
    else sessionStorage.removeItem(sessionKey);
  } catch {}
  clearTimeout(pollTimer);
  pollController?.abort();
  pollController = undefined;
  stopActivity();
  previous = undefined;
  find("details").hidden = true;
  find("clear-token").hidden = !value;
  setText("token-button", value ? "Change token" : "Use a token");
}

activityRepo.addEventListener("change", connectActivity);
find("token-button").addEventListener("click", () => {
  find("auth").hidden = !find("auth").hidden;
  if (!find("auth").hidden) find("token").focus();
});
find("auth").addEventListener("submit", event => {
  event.preventDefault();
  const input = find("token");
  if (!input.value.trim()) return;
  setToken(input.value.trim());
  input.value = "";
  find("auth").hidden = true;
  setText("auth-message", "The token is stored for this tab.");
  void poll();
});
find("clear-token").addEventListener("click", () => {
  setToken("");
  find("auth").hidden = true;
  void poll();
});
find("clear-token").hidden = !token;
setText("token-button", token ? "Change token" : "Use a token");
void poll();
</script>
</body>
</html>"#;

async fn dashboard() -> Response {
    const CSP: &str = "default-src 'none'; connect-src 'self'; style-src 'unsafe-inline'; \
        script-src 'sha256-6wAmVP3if2aIe6wzO7xOBU2oLCeE1CnpMA+2httaZHs='; base-uri 'none'; frame-ancestors 'none'; form-action 'none'";
    (
        [
            (header::CONTENT_SECURITY_POLICY, CSP),
            (header::CACHE_CONTROL, "no-store"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (header::REFERRER_POLICY, "no-referrer"),
        ],
        axum::response::Html(DASHBOARD_HTML),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::{is_loopback_bind, sync_state};

    #[test]
    fn only_explicit_loopback_ip_binds_allow_anonymous_status() {
        assert!(is_loopback_bind("127.0.0.1:8443"));
        assert!(is_loopback_bind("[::1]:8443"));
        assert!(!is_loopback_bind("0.0.0.0:8443"));
        assert!(!is_loopback_bind("[::]:8443"));
        assert!(!is_loopback_bind("example.test:8443"));
    }

    #[test]
    fn git_status_requires_a_recorded_conflict() {
        assert_eq!(sync_state(None, None, None), "untracked");
        assert_eq!(sync_state(Some(0), Some(0), None), "up_to_date");
        assert_eq!(sync_state(Some(2), Some(0), Some(1)), "ahead");
        assert_eq!(sync_state(Some(0), Some(2), None), "behind");
        assert_eq!(sync_state(Some(1), Some(2), None), "diverged");
        assert_eq!(sync_state(Some(1), Some(2), Some(1)), "conflict");
    }
}
