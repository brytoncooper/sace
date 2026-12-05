use crate::AppState;
use crate::auth::{AgentClaims, Role};
use crate::registry::RepoEntry;
use crate::rest::{RestError, authorize};
use crate::scheduler::JobLane;
use crate::telemetry::{self, MetricEvent, StatsFilter};
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use sace_engine::{ObjectStore, StoreError};
use sace_model::Commit;
use sace_store_sqlite::SqliteStore;
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Mutex, PoisonError};
use std::time::{Instant, SystemTime};

const TARGET_REF: &str = "main";
const RECENT_TOKEN_WINDOW_MS: u64 = 300_000;
const RECENT_VELOCITY_WINDOW_MS: u64 = 60_000;
const MAX_TELEMETRY_TOOLS: usize = 8;
const MAX_RECENT_COMMITS: usize = 100;

/// `?window=` telemetry spans for `GET /v1/status`; `all` (no cutoff) is the default.
const TELEMETRY_WINDOWS: [(&str, Option<u64>); 5] = [
    ("15m", Some(900_000)),
    ("1h", Some(3_600_000)),
    ("24h", Some(86_400_000)),
    ("7d", Some(604_800_000)),
    ("all", None),
];

/// Idle time after which one agent's next call starts a new telemetry session.
const SESSION_IDLE_GAP_MS: u64 = 900_000;

/// Per-agent telemetry rows reported (busiest first).
const MAX_TELEMETRY_AGENTS: usize = 16;

/// Equal-width time buckets in the telemetry activity histogram.
const TELEMETRY_BUCKETS: u64 = 16;

/// Distinct `(agent, repo)` callers remembered for `recent_clients` (oldest evicted first).
const MAX_RECENT_CLIENTS: usize = 256;

/// The machine one agent last called a repo from (`X-Sace-Host` and / or the TCP peer).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct ClientSeen {
    /// Bearer-token identity (unchanged meaning: several MCP sessions of one token share it).
    agent_id: String,
    repo_id: String,
    /// Display label of this running agent: `agent_id` for plain REST calls; for a verified MCP
    /// session `agent_id/<begin_tx label>` (as its lease is labelled), else
    /// `agent_id/<client name> · <tag6>` or `agent_id/<tag6>`.
    label: String,
    /// Non-secret 12-hex session tag (MCP sessions only; never the signed `Mcp-Session-Id`).
    #[serde(skip_serializing_if = "Option::is_none")]
    session_id: Option<String>,
    /// Sanitized MCP `clientInfo.name` of the session.
    #[serde(skip_serializing_if = "Option::is_none")]
    client_name: Option<String>,
    /// Validated `begin_tx` `agent_id` label the session named itself with.
    #[serde(skip_serializing_if = "Option::is_none")]
    tx_label: Option<String>,
    /// Sanitized `X-Sace-Host` the client declared (display only).
    host: Option<String>,
    /// Peer address (`localhost` for loopback).
    ip: Option<String>,
    last_seen_ms: u64,
    calls: u64,
}

impl ClientSeen {
    /// Best display name of the originating machine.
    fn machine(&self) -> Option<&str> {
        self.host.as_deref().or(self.ip.as_deref())
    }

    /// First six hex characters of the session tag (empty for plain calls).
    fn short_tag(&self) -> &str {
        self.session_id
            .as_deref()
            .map_or("", |tag| tag.get(..6).unwrap_or(tag))
    }

    /// Recompute `label` (equal to `lease_display_agent` output for a named tx).
    fn relabel(&mut self) {
        if self.session_id.is_none() {
            self.label.clone_from(&self.agent_id);
            return;
        }
        let short = self.short_tag();
        self.label = match (self.tx_label.as_deref(), self.client_name.as_deref()) {
            (Some(label), _) => format!("{}/{label}", self.agent_id),
            (None, Some(client)) => format!("{}/{client} · {short}", self.agent_id),
            (None, None) => format!("{}/{short}", self.agent_id),
        };
    }
}

/// `(identity, repo_id, session tag)`; the tag is empty for plain (non-session) calls.
type ClientKey = (String, String, String);

/// The entry for `key`, created (evicting the stalest beyond [`MAX_RECENT_CLIENTS`]) when new.
fn client_entry(
    clients: &mut BTreeMap<ClientKey, ClientSeen>,
    key: ClientKey,
    now_ms: u64,
) -> &mut ClientSeen {
    if !clients.contains_key(&key) && clients.len() >= MAX_RECENT_CLIENTS {
        let oldest = clients
            .iter()
            .min_by_key(|(_, seen)| seen.last_seen_ms)
            .map(|(key, _)| key.clone());
        if let Some(oldest) = oldest {
            clients.remove(&oldest);
        }
    }
    clients
        .entry(key)
        .or_insert_with_key(|(identity, repo_id, _)| ClientSeen {
            agent_id: identity.clone(),
            repo_id: repo_id.clone(),
            label: identity.clone(),
            session_id: None,
            client_name: None,
            tx_label: None,
            host: None,
            ip: None,
            last_seen_ms: now_ms,
            calls: 0,
        })
}

/// Suffix ` · <tag6>` onto session labels that several sessions of one repo share (subagents
/// naming their `begin_tx` alike stay distinct agents).
fn disambiguate_labels(clients: &mut [ClientSeen]) {
    let mut counts = BTreeMap::<(String, String), usize>::new();
    for seen in clients.iter() {
        let count = counts
            .entry((seen.repo_id.clone(), seen.label.clone()))
            .or_default();
        *count = count.saturating_add(1);
    }
    for seen in clients.iter_mut() {
        let shared = counts
            .get(&(seen.repo_id.clone(), seen.label.clone()))
            .is_some_and(|count| *count > 1);
        if shared && seen.session_id.is_some() {
            seen.label = format!("{} · {}", seen.label, seen.short_tag());
        }
    }
}

/// Shared across router clones. Keep only the latest graph summary for each registered repo.
pub(crate) struct StatusRuntime {
    started: Instant,
    graphs: Mutex<BTreeMap<String, (GraphKey, GraphStatus)>>,
    conflicts: Mutex<BTreeMap<String, (String, usize)>>,
    branch_stats: crate::branch_stats::BranchStatsCache,
    last_pulls: Mutex<BTreeMap<String, u64>>,
    telemetry: Mutex<Option<TelemetryCache>>,
    clients: Mutex<BTreeMap<ClientKey, ClientSeen>>,
}

fn file_stamp(path: &Path) -> Option<FileStamp> {
    let meta = std::fs::metadata(path).ok()?;
    Some(FileStamp {
        len: meta.len(),
        modified: meta.modified().ok(),
    })
}

struct TelemetryCache {
    path: PathBuf,
    primary: Option<FileStamp>,
    rotated: Option<FileStamp>,
    events: Vec<MetricEvent>,
}

#[derive(PartialEq, Eq)]
struct FileStamp {
    len: u64,
    modified: Option<SystemTime>,
}

impl StatusRuntime {
    pub(crate) fn valid_sub_agent(agent_id: &str, sub_agent: &str) -> bool {
        (1..=48).contains(&sub_agent.len())
            && sub_agent != agent_id
            && sub_agent
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
    }

    fn lease_display_agent(agent_id: &str, staged_json: &[u8]) -> String {
        if let Ok(metadata) = serde_json::from_slice::<Value>(staged_json)
            && metadata["kind"] == "mcp"
            && let Some(sub_agent) = metadata["display_sub_agent"].as_str()
            && Self::valid_sub_agent(agent_id, sub_agent)
        {
            return format!("{agent_id}/{sub_agent}");
        }
        agent_id.to_owned()
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "server uptime telemetry is non-replayed live observability"
    )]
    pub(crate) fn new() -> Self {
        Self {
            started: Instant::now(),
            graphs: Mutex::default(),
            conflicts: Mutex::default(),
            branch_stats: crate::branch_stats::BranchStatsCache::new(),
            last_pulls: Mutex::default(),
            telemetry: Mutex::default(),
            clients: Mutex::default(),
        }
    }

    /// Remember that `agent_id` called `repo_id` from `host` / `ip` (bounded; display only).
    pub(crate) fn record_client(
        &self,
        agent_id: &str,
        repo_id: &str,
        host: Option<String>,
        ip: Option<String>,
        now_ms: u64,
    ) {
        let mut clients = self.clients.lock().unwrap_or_else(PoisonError::into_inner);
        let key = (agent_id.to_owned(), repo_id.to_owned(), String::new());
        let seen = client_entry(&mut clients, key, now_ms);
        if host.is_some() {
            seen.host = host;
        }
        if ip.is_some() {
            seen.ip = ip;
        }
        seen.last_seen_ms = seen.last_seen_ms.max(now_ms);
        seen.calls = seen.calls.saturating_add(1);
    }

    /// Remember one VERIFIED MCP session as its own live agent, so several subagents sharing
    /// one Bearer token count separately. Its machine is copied from the identity's plain entry,
    /// which the request middleware refreshed for this very request.
    pub(crate) fn record_session_client(&self, seen: &crate::mcp_http::McpSessionSeen<'_>) {
        let mut clients = self.clients.lock().unwrap_or_else(PoisonError::into_inner);
        let base = (
            seen.agent_id.to_owned(),
            seen.repo_id.to_owned(),
            String::new(),
        );
        let machine = clients
            .get(&base)
            .map(|plain| (plain.host.clone(), plain.ip.clone()));
        let key = (
            seen.agent_id.to_owned(),
            seen.repo_id.to_owned(),
            seen.session_tag.to_owned(),
        );
        let entry = client_entry(&mut clients, key, seen.now_ms);
        entry.session_id = Some(seen.session_tag.to_owned());
        if let Some((host, ip)) = machine {
            if host.is_some() {
                entry.host = host;
            }
            if ip.is_some() {
                entry.ip = ip;
            }
        }
        if let Some(name) = seen.client_name {
            entry.client_name = Some(name.to_owned());
        }
        match seen.tx_label {
            Some(label) => entry.tx_label = Some(label.to_owned()),
            None => entry.calls = entry.calls.saturating_add(1),
        }
        entry.last_seen_ms = entry.last_seen_ms.max(seen.now_ms);
        entry.relabel();
    }

    /// The machine `agent_id` (a Bearer identity or a session display label) last called
    /// `repo_id` from, if known.
    pub(crate) fn client_machine(&self, agent_id: &str, repo_id: &str) -> Option<String> {
        self.clients
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .values()
            .filter(|seen| {
                seen.repo_id == repo_id && (seen.agent_id == agent_id || seen.label == agent_id)
            })
            .filter_map(|seen| seen.machine().map(|machine| (seen.last_seen_ms, machine)))
            .max_by_key(|(last_seen_ms, _)| *last_seen_ms)
            .map(|(_, machine)| machine.to_owned())
    }

    /// Clients that called `repo_id` within [`LIVE_AGENT_WINDOW_MS`] of `now_ms`, most recent
    /// first (`git-sync:*` excluded).
    ///
    /// Every live MCP session is its own agent; an identity's plain (non-session) entry only
    /// counts while none of its sessions is live (its MCP traffic is already those sessions).
    fn live_clients(&self, repo_id: &str, now_ms: u64) -> Vec<String> {
        let mut live: Vec<ClientSeen> = self
            .clients
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .values()
            .filter(|seen| {
                seen.repo_id == repo_id
                    && !seen.agent_id.is_empty()
                    && !is_git_sync_agent(&seen.agent_id)
                    && now_ms.saturating_sub(seen.last_seen_ms) <= LIVE_AGENT_WINDOW_MS
            })
            .cloned()
            .collect();
        let with_sessions: BTreeSet<String> = live
            .iter()
            .filter(|seen| seen.session_id.is_some())
            .map(|seen| seen.agent_id.clone())
            .collect();
        live.retain(|seen| seen.session_id.is_some() || !with_sessions.contains(&seen.agent_id));
        disambiguate_labels(&mut live);
        live.sort_by(|a, b| {
            b.last_seen_ms
                .cmp(&a.last_seen_ms)
                .then_with(|| a.label.cmp(&b.label))
        });
        live.into_iter().map(|seen| seen.label).collect()
    }

    /// Remembered callers of repos `allowed` lets the viewer see, most recent first.
    fn recent_clients<F>(&self, allowed: F) -> Vec<ClientSeen>
    where
        F: Fn(&str) -> bool,
    {
        let guard = self.clients.lock().unwrap_or_else(PoisonError::into_inner);
        // Latest activity of each `(identity, repo)`'s MCP sessions.
        let mut session_seen = BTreeMap::<(&str, &str), u64>::new();
        for seen in guard.values().filter(|seen| seen.session_id.is_some()) {
            let last = session_seen
                .entry((seen.agent_id.as_str(), seen.repo_id.as_str()))
                .or_default();
            *last = (*last).max(seen.last_seen_ms);
        }
        // A plain entry whose traffic its sessions already explain is folded into them.
        let explained = |seen: &ClientSeen| {
            seen.session_id.is_none()
                && session_seen
                    .get(&(seen.agent_id.as_str(), seen.repo_id.as_str()))
                    .is_some_and(|last| {
                        last.saturating_add(LIVE_AGENT_WINDOW_MS) >= seen.last_seen_ms
                    })
        };
        let mut clients: Vec<ClientSeen> = guard
            .values()
            .filter(|seen| allowed(&seen.repo_id) && !explained(seen))
            .cloned()
            .collect();
        drop(guard);
        disambiguate_labels(&mut clients);
        clients.sort_by(|a, b| {
            b.last_seen_ms
                .cmp(&a.last_seen_ms)
                .then_with(|| a.agent_id.cmp(&b.agent_id))
        });
        clients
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

    pub(crate) fn record_git_pull(&self, repo: &str, now_ms: u64) {
        let mut pulls = self
            .last_pulls
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let last_pull = pulls.entry(repo.to_owned()).or_insert(now_ms);
        *last_pull = (*last_pull).max(now_ms);
    }

    fn last_pull_ms(&self, repo: &str) -> Option<u64> {
        self.last_pulls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(repo)
            .copied()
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
        self.last_pulls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|repo, _| registered(repo));
        self.clients
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|(_, repo, _), _| registered(repo));
    }

    fn repo_graph(
        &self,
        entry: &RepoEntry,
        store: &SqliteStore,
        tracking_ref: &str,
    ) -> Result<GraphStatus, StoreError> {
        let key = GraphKey {
            db_path: entry.db_path.clone(),
            target: store.status_ref_head(TARGET_REF)?,
            tracking: store.status_ref_head(tracking_ref)?,
            tracking_ref: tracking_ref.to_owned(),
            refs: store.list_refs(),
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
        let graph = graph_status(store, &key, &self.branch_stats)?;
        self.graphs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(entry.repo_id.clone(), (key, graph.clone()));
        Ok(graph)
    }

    fn telemetry_status<F>(
        &self,
        data_dir: &Path,
        now_ms: u64,
        window: Option<&str>,
        allowed: F,
    ) -> TelemetryStatus
    where
        F: Fn(&str) -> bool,
    {
        let path = telemetry::log_path(data_dir);
        let mut rotated = path.as_os_str().to_os_string();
        rotated.push(".1");
        let primary_stamp = file_stamp(&path);
        let rotated_stamp = file_stamp(Path::new(&rotated));

        let mut cache_guard = self
            .telemetry
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let needs_reload = cache_guard.as_ref().is_none_or(|cache| {
            cache.path != path || cache.primary != primary_stamp || cache.rotated != rotated_stamp
        });
        if needs_reload {
            let events = telemetry::read_events(&path).unwrap_or_default();
            *cache_guard = Some(TelemetryCache {
                path,
                primary: primary_stamp,
                rotated: rotated_stamp,
                events,
            });
        }
        let events = cache_guard
            .as_ref()
            .map_or(&[][..], |cache| cache.events.as_slice());
        summarize_telemetry(events, now_ms, window, &allowed)
    }
}

#[derive(PartialEq, Eq)]
struct GraphKey {
    db_path: PathBuf,
    target: Option<String>,
    tracking: Option<String>,
    /// The resolved `[bridges.git]` tracking ref (#194): part of the key, so editing
    /// `sace.toml` / `local.toml` re-ranks the branches.
    tracking_ref: String,
    refs: BTreeMap<String, String>,
}

#[derive(Clone, Default)]
struct GraphStatus {
    symbol_count: u64,
    container_count: usize,
    last_commit: Option<CommitStatus>,
    ahead: Option<usize>,
    behind: Option<usize>,
    branches: Vec<BranchStatus>,
    recent_commits: Vec<RecentCommitStatus>,
    merges_count: usize,
    recent_agents: Vec<String>,
}

#[derive(Clone, Serialize)]
struct CommitStatus {
    commit_id: String,
    timestamp_ms: Option<u64>,
    agent_id: String,
    message: Option<String>,
}

#[derive(Clone, Serialize)]
struct TelemetryToolStatus {
    tool: String,
    calls: usize,
    failures: usize,
    p50_ms: Option<u64>,
    p95_ms: Option<u64>,
    avg_response_bytes: Option<f64>,
    response_bytes: usize,
    estimated_tokens: usize,
}

#[derive(Clone, Default, Serialize)]
struct TelemetryStatus {
    calls: usize,
    ok: usize,
    failed: usize,
    truncated: usize,
    commits: usize,
    /// `null` without commits (and the other ratios / percentiles without samples).
    calls_per_commit: Option<f64>,
    response_bytes: usize,
    avg_response_bytes: Option<f64>,
    estimated_tokens: usize,
    p50_ms: Option<u64>,
    p95_ms: Option<u64>,
    avg_ms: f64,
    recent_calls_per_min: usize,
    recent_tokens: usize,
    tools: Vec<TelemetryToolStatus>,
    #[serde(skip)]
    coordination: CoordinationStatus,
    /// Selected `?window=`: `15m`, `1h`, `24h`, `7d` or `all`; every field above is scoped to it.
    window: &'static str,
    /// Earliest / latest matching call in the window.
    since_ms: Option<u64>,
    until_ms: Option<u64>,
    /// Earliest call and call count across the whole (repo-scoped) telemetry log.
    all_time_since_ms: Option<u64>,
    all_time_calls: usize,
    /// Working sessions: per-agent session (or repo) streams split on a 15-minute idle gap.
    session_count: usize,
    /// Distinct running agent instances: one per `(token, MCP session tag)`, or per token for
    /// legacy events without a session id (8 subagents sharing one token count as 8).
    agent_count: usize,
    /// Distinct Bearer-token identities (`agent_id`) behind those instances.
    identity_count: usize,
    avg_calls_per_session: Option<f64>,
    avg_tokens_per_session: usize,
    agents: Vec<TelemetryAgentStatus>,
    /// Width of each `buckets` entry in milliseconds (`0` when there are no buckets).
    bucket_ms: u64,
    buckets: Vec<TelemetryBucket>,
}

/// One agent's activity inside the selected telemetry window.
#[derive(Clone, Serialize)]
struct TelemetryAgentStatus {
    agent: String,
    calls: usize,
    sessions: usize,
    avg_calls_per_session: Option<f64>,
    estimated_tokens: usize,
    p50_ms: Option<u64>,
    last_seen_ms: u64,
}

/// Calls and estimated response tokens starting at `ts_ms` (one histogram bucket).
#[derive(Clone, Serialize)]
struct TelemetryBucket {
    ts_ms: u64,
    calls: usize,
    estimated_tokens: usize,
}

#[derive(Clone, Serialize)]
struct RecentCommitStatus {
    commit_id: String,
    parents: Vec<String>,
    agent_id: String,
    message: Option<String>,
    timestamp_ms: Option<u64>,
    changed_symbols: usize,
    is_merge: bool,
}

#[derive(Clone, Default, Serialize)]
struct BranchStatus {
    name: String,
    commit_id: String,
    is_default: bool,
    is_tracking: bool,
    symbols_added: usize,
    symbols_modified: usize,
    symbols_removed: usize,
    commits_ahead: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_commit_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_agent_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_message: Option<String>,
}

fn graph_status(
    store: &SqliteStore,
    key: &GraphKey,
    branch_stats: &crate::branch_stats::BranchStatsCache,
) -> Result<GraphStatus, StoreError> {
    let mut branches = collect_branches(&key.refs, &key.tracking_ref);
    for branch in &mut branches {
        let stats = branch_stats.get_or_compute(store, &branch.commit_id, key.target.as_deref());
        branch.symbols_added = stats.symbols_added;
        branch.symbols_modified = stats.symbols_modified;
        branch.symbols_removed = stats.symbols_removed;
        branch.commits_ahead = stats.commits_ahead;
        branch.last_commit_ms = stats.last_commit_ms;
        branch.last_agent_id = stats.last_agent_id;
        branch.last_message = stats.last_message;
    }
    let mut recent_commits = collect_recent_commits(store, &key.refs);
    let merges_count = recent_commits
        .iter()
        .filter(|commit| commit.is_merge)
        .count();
    let mut seen_agents = BTreeSet::new();
    let recent_agents: Vec<String> = recent_commits
        .iter()
        .filter(|commit| !commit.agent_id.is_empty() && !is_git_sync_agent(&commit.agent_id))
        .filter(|commit| seen_agents.insert(commit.agent_id.clone()))
        .map(|commit| commit.agent_id.clone())
        .collect();
    // Counted above from the true recent window; the anchor only keeps `main` drawable.
    append_trunk_anchor(store, &key.refs, &mut recent_commits);
    let Some(target) = key.target.as_deref() else {
        return Ok(GraphStatus {
            branches,
            recent_commits,
            merges_count,
            recent_agents,
            ..GraphStatus::default()
        });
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
        branches,
        recent_commits,
        merges_count,
        recent_agents,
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

fn collect_recent_commits(
    store: &SqliteStore,
    refs: &BTreeMap<String, String>,
) -> Vec<RecentCommitStatus> {
    let mut visited = BTreeSet::<String>::new();
    let mut frontier = BTreeSet::<(u64, u64, String)>::new();
    let mut loaded = BTreeMap::<String, Commit>::new();
    for commit_id in refs.values() {
        if visited.insert(commit_id.clone())
            && let Ok(commit) = store.get_commit(commit_id)
        {
            frontier.insert((
                commit.seq,
                commit.timestamp_ms.unwrap_or(0),
                commit.commit_id.clone(),
            ));
            loaded.insert(commit.commit_id.clone(), commit);
        }
    }
    let mut recent = Vec::with_capacity(MAX_RECENT_COMMITS);
    while recent.len() < MAX_RECENT_COMMITS {
        let Some((_, _, commit_id)) = frontier.pop_last() else {
            break;
        };
        let Some(commit) = loaded.remove(&commit_id) else {
            continue;
        };
        for parent_id in &commit.parents {
            if visited.insert(parent_id.clone())
                && let Ok(parent) = store.get_commit(parent_id)
            {
                frontier.insert((
                    parent.seq,
                    parent.timestamp_ms.unwrap_or(0),
                    parent.commit_id.clone(),
                ));
                loaded.insert(parent.commit_id.clone(), parent);
            }
        }
        recent.push(recent_commit_status(commit));
    }
    recent
}

#[cfg(test)]
#[test]
fn recent_commits_use_sequence_before_timestamp() -> Result<(), Box<dyn std::error::Error>> {
    let mut store = SqliteStore::open_in_memory(16)?;
    let snapshot = store.put_snapshot(sace_model::Snapshot::from_maps(
        BTreeMap::new(),
        BTreeMap::new(),
    ))?;
    let local = Commit::new(Vec::new(), snapshot.clone(), "local", 0, BTreeSet::new())
        .with_meta(None, Some(1_000));
    let local_id = store.put_commit(local)?;
    let upstream = Commit::new(
        vec![local_id.clone()],
        snapshot,
        "git-sync",
        1,
        BTreeSet::new(),
    );
    let upstream_id = store.put_commit(upstream)?;
    let refs = BTreeMap::from([
        (TARGET_REF.to_owned(), local_id),
        ("origin-main".to_owned(), upstream_id.clone()),
    ]);

    let commits = collect_recent_commits(&store, &refs);
    assert_eq!(
        commits.first().map(|commit| commit.commit_id.as_str()),
        Some(upstream_id.as_str())
    );
    Ok(())
}

fn recent_commit_status(commit: Commit) -> RecentCommitStatus {
    RecentCommitStatus {
        is_merge: commit.parents.len() > 1,
        commit_id: commit.commit_id,
        parents: commit.parents,
        agent_id: commit.agent_id,
        message: commit.message,
        timestamp_ms: commit.timestamp_ms,
        changed_symbols: commit.written_symbols.len(),
    }
}

/// Keep `main` drawable as the graph's trunk: when its tip is older than the recent window,
/// append that tip so feature branches forked off `main` can be anchored to it.
fn append_trunk_anchor(
    store: &SqliteStore,
    refs: &BTreeMap<String, String>,
    recent: &mut Vec<RecentCommitStatus>,
) {
    if let Some(tip) = refs.get(TARGET_REF)
        && !recent.iter().any(|commit| &commit.commit_id == tip)
        && let Ok(commit) = store.get_commit(tip)
    {
        recent.push(recent_commit_status(commit));
    }
}

fn collect_branches(refs: &BTreeMap<String, String>, tracking_ref: &str) -> Vec<BranchStatus> {
    let mut branches: Vec<BranchStatus> = refs
        .iter()
        .map(|(name, commit_id)| BranchStatus {
            is_default: name == TARGET_REF,
            is_tracking: name == tracking_ref,
            name: name.clone(),
            commit_id: commit_id.clone(),
            ..BranchStatus::default()
        })
        .collect();
    branches.sort_by(|left, right| {
        let rank = |branch: &BranchStatus| {
            if branch.is_default {
                0_u8
            } else if branch.is_tracking {
                1_u8
            } else {
                2_u8
            }
        };
        rank(left)
            .cmp(&rank(right))
            .then_with(|| left.name.cmp(&right.name))
    });
    branches
}

fn summarize_telemetry(
    events: &[MetricEvent],
    now_ms: u64,
    window: Option<&str>,
    allowed: &dyn Fn(&str) -> bool,
) -> TelemetryStatus {
    let (window, window_ms) = telemetry_window(window);
    let cutoff = window_ms.map(|span| now_ms.saturating_sub(span));
    let in_scope = |event: &MetricEvent| allowed(&event.repo);
    let in_window =
        |event: &MetricEvent| in_scope(event) && cutoff.is_none_or(|cutoff| event.ts_ms >= cutoff);
    let scoped: Vec<MetricEvent>;
    let matching: &[MetricEvent] = if events.iter().all(in_window) {
        events
    } else {
        scoped = events
            .iter()
            .filter(|event| in_window(event))
            .cloned()
            .collect();
        &scoped
    };
    let report = telemetry::summarize(matching, StatsFilter::default());
    let coordination = coordination_status(matching, &report);
    let cutoff_1m = now_ms.saturating_sub(RECENT_VELOCITY_WINDOW_MS);
    let cutoff_5m = now_ms.saturating_sub(RECENT_TOKEN_WINDOW_MS);
    let mut recent_calls_per_min = 0usize;
    let mut recent_bytes_5m = 0usize;
    let mut tool_bytes = BTreeMap::<&str, usize>::new();
    for event in matching {
        if event.ts_ms >= cutoff_1m {
            recent_calls_per_min = recent_calls_per_min.saturating_add(1);
        }
        if event.ts_ms >= cutoff_5m {
            recent_bytes_5m = recent_bytes_5m.saturating_add(event.response_bytes);
        }
        let entry = tool_bytes.entry(event.tool.as_str()).or_default();
        *entry = entry.saturating_add(event.response_bytes);
    }
    let mut tools: Vec<TelemetryToolStatus> = report
        .tools
        .into_iter()
        .map(|(tool, stats)| {
            let response_bytes = tool_bytes.get(tool.as_str()).copied().unwrap_or(0);
            TelemetryToolStatus {
                tool,
                calls: stats.calls,
                failures: stats.failures,
                p50_ms: stats.p50_ms,
                p95_ms: stats.p95_ms,
                avg_response_bytes: stats.avg_response_bytes,
                response_bytes,
                estimated_tokens: response_bytes / 4,
            }
        })
        .collect();
    tools.sort_by(|left, right| {
        right
            .calls
            .cmp(&left.calls)
            .then_with(|| right.response_bytes.cmp(&left.response_bytes))
            .then_with(|| left.tool.cmp(&right.tool))
    });
    tools.truncate(MAX_TELEMETRY_TOOLS);
    let mut status = TelemetryStatus {
        calls: report.total_calls,
        ok: report.ok_calls,
        failed: report.failed_calls,
        truncated: report.truncated_calls,
        commits: report.total_commits,
        calls_per_commit: report.calls_per_commit,
        response_bytes: report.total_response_bytes,
        avg_response_bytes: report.avg_response_bytes,
        estimated_tokens: report.total_response_bytes / 4,
        p50_ms: report.overall_p50_ms,
        p95_ms: report.overall_p95_ms,
        avg_ms: avg_ms(report.total_duration_ms, report.total_calls),
        recent_calls_per_min,
        recent_tokens: recent_bytes_5m / 4,
        tools,
        coordination,
        window,
        all_time_calls: events.iter().filter(|event| in_scope(event)).count(),
        all_time_since_ms: events
            .iter()
            .filter(|event| in_scope(event))
            .map(|event| event.ts_ms)
            .min(),
        ..TelemetryStatus::default()
    };
    let range = window_ms.map(|span| (now_ms.saturating_sub(span), now_ms));
    record_telemetry_activity(&mut status, matching, range);
    status
}

/// Parse `?window=` (`15m`, `1h`, `24h`, `7d`, `all`; trimmed, case-insensitive) into its
/// canonical name and span. Anything else falls back to `all` so callers never break.
fn telemetry_window(raw: Option<&str>) -> (&'static str, Option<u64>) {
    raw.map(str::trim)
        .and_then(|raw| {
            TELEMETRY_WINDOWS
                .iter()
                .find(|(name, _)| raw.eq_ignore_ascii_case(name))
        })
        .copied()
        .unwrap_or(("all", None))
}

/// Fill the window-scoped activity fields: observed span, idle-gap sessions, per-agent
/// rollups and the call / token histogram. `range` is the fixed window (`None` = `all`,
/// which spans the first through the last matching event).
fn record_telemetry_activity(
    status: &mut TelemetryStatus,
    events: &[MetricEvent],
    range: Option<(u64, u64)>,
) {
    status.since_ms = events.iter().map(|event| event.ts_ms).min();
    status.until_ms = events.iter().map(|event| event.ts_ms).max();
    let sessions = telemetry_sessions(events);
    status.session_count = sessions
        .values()
        .fold(0_usize, |total, count| total.saturating_add(*count));
    (status.agent_count, status.identity_count) = telemetry_instance_counts(events);
    status.avg_calls_per_session = telemetry::ratio(status.calls, status.session_count);
    status.avg_tokens_per_session = status
        .estimated_tokens
        .checked_div(status.session_count)
        .unwrap_or(0);
    status.agents = telemetry_agents(events, &sessions);
    let range = range.or(status.since_ms.zip(status.until_ms));
    (status.bucket_ms, status.buckets) = telemetry_buckets(events, range);
}

/// The 12-hex session tag of a telemetry `session_id`. Older logs hold the full SHA-256 hex of
/// the same token, whose prefix IS the tag, so a session spanning the upgrade counts once.
fn telemetry_session_key(session_id: &str) -> &str {
    session_id
        .get(..crate::session_token::SESSION_TAG_LEN)
        .unwrap_or(session_id)
}

/// `(agent instances, token identities)`. An instance is a distinct `(agent_id, session tag)`;
/// legacy events without a session id fall back to one instance per `agent_id`.
fn telemetry_instance_counts(events: &[MetricEvent]) -> (usize, usize) {
    let mut instances = BTreeSet::<(&str, &str)>::new();
    let mut identities = BTreeSet::<&str>::new();
    for event in events {
        identities.insert(event.agent_id.as_str());
        instances.insert((
            event.agent_id.as_str(),
            telemetry_session_key(&event.session_id),
        ));
    }
    (instances.len(), identities.len())
}

/// Working sessions per agent. Each `(agent, session id)` stream, or `(agent, repo)` for
/// events without a session id, splits wherever it idles longer than
/// [`SESSION_IDLE_GAP_MS`], so one long-lived MCP connection reused across days still
/// counts as separate working sessions.
fn telemetry_sessions(events: &[MetricEvent]) -> BTreeMap<&str, usize> {
    let mut streams = BTreeMap::<(&str, bool, &str), Vec<u64>>::new();
    for event in events {
        let has_session = !event.session_id.is_empty();
        let scope = if has_session {
            telemetry_session_key(&event.session_id)
        } else {
            event.repo.as_str()
        };
        streams
            .entry((event.agent_id.as_str(), has_session, scope))
            .or_default()
            .push(event.ts_ms);
    }
    let mut sessions = BTreeMap::<&str, usize>::new();
    for ((agent, _, _), mut stamps) in streams {
        stamps.sort_unstable();
        let splits = stamps
            .windows(2)
            .filter(|pair| pair[1].saturating_sub(pair[0]) > SESSION_IDLE_GAP_MS)
            .count();
        let count = sessions.entry(agent).or_default();
        *count = count.saturating_add(splits.saturating_add(1));
    }
    sessions
}

/// Per-agent rollups, busiest first, capped at [`MAX_TELEMETRY_AGENTS`].
fn telemetry_agents(
    events: &[MetricEvent],
    sessions: &BTreeMap<&str, usize>,
) -> Vec<TelemetryAgentStatus> {
    let mut samples = BTreeMap::<&str, (Vec<u64>, usize, u64)>::new();
    for event in events {
        let (durations, bytes, last_seen_ms) = samples.entry(event.agent_id.as_str()).or_default();
        durations.push(event.duration_ms);
        *bytes = bytes.saturating_add(event.response_bytes);
        *last_seen_ms = (*last_seen_ms).max(event.ts_ms);
    }
    let mut agents: Vec<TelemetryAgentStatus> = samples
        .into_iter()
        .map(|(agent, (mut durations, bytes, last_seen_ms))| {
            durations.sort_unstable();
            let calls = durations.len();
            let agent_sessions = sessions.get(agent).copied().unwrap_or(0);
            TelemetryAgentStatus {
                agent: agent.to_owned(),
                calls,
                sessions: agent_sessions,
                avg_calls_per_session: telemetry::ratio(calls, agent_sessions),
                estimated_tokens: bytes / 4,
                p50_ms: telemetry::percentile(&durations, 50),
                last_seen_ms,
            }
        })
        .collect();
    agents.sort_by(|left, right| {
        right
            .calls
            .cmp(&left.calls)
            .then_with(|| right.last_seen_ms.cmp(&left.last_seen_ms))
            .then_with(|| left.agent.cmp(&right.agent))
    });
    agents.truncate(MAX_TELEMETRY_AGENTS);
    agents
}

/// [`TELEMETRY_BUCKETS`] equal-width call / token buckets tiling the inclusive `range`,
/// with the bucket width in ms. No buckets without a range (no events under `all`).
fn telemetry_buckets(
    events: &[MetricEvent],
    range: Option<(u64, u64)>,
) -> (u64, Vec<TelemetryBucket>) {
    let Some((start, end)) = range else {
        return (0, Vec::new());
    };
    let span = end.saturating_sub(start).saturating_add(1);
    let width = span.div_ceil(TELEMETRY_BUCKETS).max(1);
    let mut buckets: Vec<TelemetryBucket> = (0..TELEMETRY_BUCKETS)
        .map(|index| TelemetryBucket {
            ts_ms: start.saturating_add(index.saturating_mul(width)),
            calls: 0,
            estimated_tokens: 0,
        })
        .collect();
    let mut bytes = vec![0_usize; buckets.len()];
    let last = buckets.len().saturating_sub(1);
    for event in events {
        let offset = event.ts_ms.saturating_sub(start) / width;
        let index = usize::try_from(offset).map_or(last, |index| index.min(last));
        if let (Some(bucket), Some(total)) = (buckets.get_mut(index), bytes.get_mut(index)) {
            bucket.calls = bucket.calls.saturating_add(1);
            *total = total.saturating_add(event.response_bytes);
        }
    }
    for (bucket, total) in buckets.iter_mut().zip(bytes) {
        bucket.estimated_tokens = total / 4;
    }
    (width, buckets)
}

#[expect(
    clippy::cast_precision_loss,
    reason = "telemetry average latency is approximate display observability"
)]
fn avg_ms(total_duration_ms: u64, total_calls: usize) -> f64 {
    if total_calls == 0 {
        0.0
    } else {
        total_duration_ms as f64 / total_calls as f64
    }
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
    live_adapters: Option<Vec<Value>>,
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
    let (db_health, graph, leases, lease_agents, git_sync, policy) =
        match SqliteStore::open_status_reader(&entry.db_path) {
            Ok(store) => {
                let target = resolved_git_target(state, entry, &store);
                let graph = state.status.repo_graph(entry, &store, &target.tracking_ref);
                let leases = store.status_live_leases(now_ms).ok();
                let lease_agents = store
                    .list_active_txs(None)
                    .ok()
                    .map(|rows| {
                        let mut seen = BTreeSet::new();
                        rows.into_iter()
                            .filter(|row| {
                                row.lease_expires_at_ms > now_ms && !row.agent_id.is_empty()
                            })
                            .map(|row| {
                                StatusRuntime::lease_display_agent(&row.agent_id, &row.staged_json)
                            })
                            .filter(|agent| seen.insert(agent.clone()))
                            .collect()
                    })
                    .unwrap_or_default();
                let git_sync = graph.as_ref().map_or_else(
                    |_| json!({"state": "unavailable"}),
                    |graph| git_sync_status(state, entry, &store, graph, &target),
                );
                let health = if graph.is_ok() && leases.is_some() {
                    "healthy"
                } else {
                    "unavailable"
                };
                let policy = repo_policy_summary(&store);
                (health, graph.ok(), leases, lease_agents, git_sync, policy)
            }
            Err(_) if db_missing => (
                "uninitialized",
                None,
                Some(0),
                Vec::new(),
                json!({"state": "untracked"}),
                None,
            ),
            Err(_) => (
                "unavailable",
                None,
                None,
                Vec::new(),
                json!({"state": "unavailable"}),
                None,
            ),
        };
    let recent_agents = graph
        .as_ref()
        .map_or(&[][..], |value| value.recent_agents.as_slice());
    let live_clients = state.status.live_clients(&entry.repo_id, now_ms);
    let active_agents = merge_active_agents(&lease_agents, &live_clients);
    // Keyed by display label AND by bare Bearer identity (commit `agent_id`s are identities).
    let agent_hosts: BTreeMap<&str, String> = active_agents
        .iter()
        .flat_map(|agent| {
            let identity = agent.split_once('/').map_or(agent.as_str(), |(id, _)| id);
            [agent.as_str(), identity]
        })
        .filter_map(|agent| {
            state
                .status
                .client_machine(agent, &entry.repo_id)
                .map(|machine| (agent, machine))
        })
        .collect();
    json!({
        "repo_id": entry.repo_id,
        "db_health": db_health,
        "db_bytes": db_bytes,
        "wal_bytes": wal_bytes,
        "symbol_count": graph.as_ref().map(|value| value.symbol_count),
        "container_count": graph.as_ref().map(|value| value.container_count),
        "last_commit": graph.as_ref().and_then(|value| value.last_commit.as_ref()),
        "active_leases": leases,
        "adapters": live_adapters.unwrap_or_else(|| adapter_status(state, entry, None)),
        "git_sync": git_sync,
        "policy": policy,
        "branches": graph.as_ref().map_or(&[][..], |value| value.branches.as_slice()),
        "recent_commits": graph.as_ref().map_or(&[][..], |value| value.recent_commits.as_slice()),
        "merges_count": graph.as_ref().map_or(0, |value| value.merges_count),
        "active_agents": active_agents,
        "recent_agents": recent_agents,
        "lease_agents": lease_agents,
        "agent_hosts": agent_hosts,
    })
}

/// How recently an MCP client must have called a repo to count as an active agent.
const LIVE_AGENT_WINDOW_MS: u64 = 5 * 60 * 1000;

/// `git-sync:<sha>` commits are Git imports, never an agent at work.
fn is_git_sync_agent(agent: &str) -> bool {
    agent.starts_with("git-sync:")
}

/// Agents working right now: open-lease holders plus MCP clients seen within
/// [`LIVE_AGENT_WINDOW_MS`]. Historical committers and `git-sync:*` imports never count.
fn merge_active_agents(lease_agents: &[String], live_clients: &[String]) -> Vec<String> {
    let countable = |agent: &str| !agent.is_empty() && !is_git_sync_agent(agent);
    let mut seen = BTreeSet::new();
    let mut active = Vec::new();
    for agent in lease_agents {
        // An unnamed lease `X` is held by one of `X`'s live MCP sessions (`X/...`), and a named
        // lease `X/n` shared by several sessions by `X/n · <tag>`: each session is listed
        // below as its own agent, so counting the lease too would double-count it.
        let session_prefix = format!("{agent}/");
        let shared_prefix = format!("{agent} · ");
        let held_by_live_session = live_clients.iter().any(|client| {
            client.starts_with(&shared_prefix)
                || (!agent.contains('/') && client.starts_with(&session_prefix))
        });
        if countable(agent) && !held_by_live_session && seen.insert(agent.as_str()) {
            active.push(agent.clone());
        }
    }
    for client in live_clients {
        // A lease labelled `client/sub` already represents this identity.
        let prefix = format!("{client}/");
        let covered = lease_agents.iter().any(|agent| agent.starts_with(&prefix));
        if countable(client) && !covered && seen.insert(client.as_str()) {
            active.push(client.clone());
        }
    }
    active
}

/// One caller machine with the agents (MCP sessions, or plain identities) live on it.
#[derive(Debug, Default, Serialize)]
struct MachineStatus {
    /// Declared `X-Sace-Host`, else the peer address, else `unknown`.
    machine: String,
    ips: BTreeSet<String>,
    /// Display labels of the agents seen within [`LIVE_AGENT_WINDOW_MS`].
    agents: BTreeSet<String>,
    /// `agents.len()`: distinct live sessions, not one per Bearer token.
    agent_count: usize,
    calls: u64,
    last_seen_ms: u64,
}

/// Group `clients` (already viewer-scoped) by machine, most recently active first.
fn connected_machines(clients: &[ClientSeen], now_ms: u64) -> Vec<MachineStatus> {
    let mut machines = BTreeMap::<&str, MachineStatus>::new();
    for seen in clients {
        let name = seen.machine().unwrap_or("unknown");
        let machine = machines.entry(name).or_insert_with(|| MachineStatus {
            machine: name.to_owned(),
            ..MachineStatus::default()
        });
        if let Some(ip) = &seen.ip {
            machine.ips.insert(ip.clone());
        }
        if !is_git_sync_agent(&seen.agent_id)
            && now_ms.saturating_sub(seen.last_seen_ms) <= LIVE_AGENT_WINDOW_MS
        {
            machine.agents.insert(seen.label.clone());
        }
        machine.calls = machine.calls.saturating_add(seen.calls);
        machine.last_seen_ms = machine.last_seen_ms.max(seen.last_seen_ms);
    }
    let mut machines: Vec<MachineStatus> = machines
        .into_values()
        .map(|mut machine| {
            machine.agent_count = machine.agents.len();
            machine
        })
        .collect();
    machines.sort_by(|a, b| {
        b.last_seen_ms
            .cmp(&a.last_seen_ms)
            .then_with(|| a.machine.cmp(&b.machine))
    });
    machines
}

fn adapter_status(
    state: &AppState,
    entry: &RepoEntry,
    handle: Option<&crate::registry::RepoHandle>,
) -> Vec<Value> {
    let residency = handle.map_or_else(Vec::new, crate::registry::RepoHandle::adapter_residency);
    let adapters = handle.map_or_else(
        || {
            let specs = if entry.adapters.is_empty() {
                &state.registry.config().default_adapters
            } else {
                &entry.adapters
            };
            specs
                .iter()
                .map(|(language, _)| (language.clone(), "idle"))
                .collect()
        },
        crate::registry::RepoHandle::adapter_health,
    );
    adapters
        .into_iter()
        .map(|(language, health)| {
            let resident = residency.iter().find(|adapter| adapter.language == language);
            json!({
                "language": language,
                "health": health,
                "residency": resident.map_or("sleeping", |adapter| adapter.state),
                "live_pids": resident.map_or(0, |adapter| adapter.live_pids),
                "last_used_ms": resident.and_then(|adapter| adapter.last_used_ms),
                "idle_ttl_secs": resident.map_or(state.registry.config().adapter_idle_secs, |adapter| adapter.idle_ttl_secs),
                "rss_bytes": resident.map_or(0, |adapter| adapter.rss_bytes),
            })
        })
        .collect()
}

/// The repo's resolved `[bridges.git]` target (#193, #194): what the UI draws as the Git row.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ResolvedGitTarget {
    remote: String,
    branch: String,
    tracking_ref: String,
    /// Why `sace.toml` / `local.toml` could not be resolved; the built-in target is shown then.
    config_error: Option<String>,
}

/// `[bridges.git]` through the one strict resolver shared with `export_pr`, `git pull` and the
/// background sync ([`crate::repo_layout::git_bridge_strict`]). Status never fails on a bad
/// config: it reports the built-in `origin` / `main` / `origin-main` plus `config_error`.
fn resolved_git_target(
    state: &AppState,
    entry: &RepoEntry,
    store: &SqliteStore,
) -> ResolvedGitTarget {
    let resolved = crate::repo_layout::git_bridge_strict(
        store,
        &state.registry.config().data_dir,
        &entry.repo_id,
    );
    let (bridge, config_error) = match resolved {
        Ok(bridge) => (bridge, None),
        Err(error) => (sace_mcp::repo_config::GitBridge::default(), Some(error)),
    };
    let target = bridge.export_target();
    ResolvedGitTarget {
        remote: target.remote,
        branch: target.branch,
        tracking_ref: target.tracking_ref,
        config_error,
    }
}

#[derive(Serialize)]
struct GitSyncStatus<'a> {
    state: &'static str,
    /// The resolved `[bridges.git]` remote / branch / SACE tracking ref (#194).
    remote: &'a str,
    branch: &'a str,
    tracking_ref: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    config_error: Option<&'a str>,
    last_synced_git_sha: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_synced_at_ms: Option<u64>,
    auto_sync_interval_seconds: Option<u64>,
    auto_sync_last_attempt_ms: Option<u64>,
    auto_sync_outcome: Option<&'a str>,
    ahead: Option<usize>,
    behind: Option<usize>,
    conflicts: Option<usize>,
}

fn git_sync_status(
    state: &AppState,
    entry: &RepoEntry,
    store: &SqliteStore,
    graph: &GraphStatus,
    target: &ResolvedGitTarget,
) -> Value {
    let git_sha = store
        .get_git_ref_cursor(&target.tracking_ref)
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
        .status_ref_head(&target.tracking_ref)
        .ok()
        .flatten()
        .and_then(|tracking| state.status.conflict_count(&entry.repo_id, &tracking))
        .or(background_conflicts)
        .filter(|_| graph.behind.is_some_and(|behind| behind > 0));
    let auto_sync_last_attempt_ms = auto_sync
        .as_ref()
        .and_then(|status| status["last"]["last_attempt_ms"].as_u64());
    let last_synced_at_ms = state
        .status
        .last_pull_ms(&entry.repo_id)
        .or(auto_sync_last_attempt_ms);
    json!(GitSyncStatus {
        state: sync_state(graph.ahead, graph.behind, conflicts),
        remote: &target.remote,
        branch: &target.branch,
        tracking_ref: &target.tracking_ref,
        config_error: target.config_error.as_deref(),
        last_synced_git_sha: git_sha,
        last_synced_at_ms,
        auto_sync_interval_seconds: auto_sync
            .as_ref()
            .and_then(|status| status["interval_secs"].as_u64()),
        auto_sync_last_attempt_ms,
        auto_sync_outcome: auto_sync
            .as_ref()
            .and_then(|status| status["last"]["outcome"].as_str()),
        ahead: graph.ahead,
        behind: graph.behind,
        conflicts,
    })
}

fn status_snapshot(state: &AppState, claims: Option<&AgentClaims>, window: Option<&str>) -> Value {
    let now_ms = state.clock.now_ms();
    let metrics = &state.metrics;
    metrics.refresh_process_sample(now_ms);
    let rss = metrics.process_rss_bytes_gauge.load(Ordering::Relaxed);
    let entries = state.registry.list();
    state.status.retain_registered(&entries);
    let allowed = |id: &str| claims.is_none_or(|agent| agent.can_access(id, Role::Read));
    let telemetry = state
        .status
        .telemetry_status(&state.config.data_dir, now_ms, window, allowed);
    let mut adapters = BTreeMap::new();
    let mut queue_depth = 0;
    let mut active_workers = 0;
    let mut worker_capacity = 0;
    for handle in state.registry.open_repo_handles_snapshot() {
        if !allowed(handle.repo_id()) {
            continue;
        }
        adapters.insert(
            handle.repo_id().to_owned(),
            adapter_status(state, &handle.entry(), Some(&handle)),
        );
        let pool = handle.compiler_pool();
        queue_depth += pool.queued();
        active_workers += pool.active_workers();
        worker_capacity += pool.max_workers();
    }
    let repos: Vec<_> = entries
        .iter()
        .filter(|entry| allowed(&entry.repo_id))
        .map(|entry| repo_status(state, entry, adapters.remove(&entry.repo_id), now_ms))
        .collect();
    let recent_clients = state.status.recent_clients(allowed);
    let connected_machines = connected_machines(&recent_clients, now_ms);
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
    // `rss_bytes` is the whole process tree: the server itself plus its adapter descendants.
    let sampled = rss > 0;
    let server = json!({
        "rss_bytes": sampled.then_some(rss),
        "server_rss_bytes": sampled.then(|| metrics.server_rss_bytes_gauge.load(Ordering::Relaxed)),
        "adapters_rss_bytes": sampled.then(|| metrics.adapters_rss_bytes_gauge.load(Ordering::Relaxed)),
        "adapter_process_count": sampled.then(|| metrics.adapter_process_count_gauge.load(Ordering::Relaxed)),
        "adapter_groups": metrics.adapter_groups(),
    });
    json!({
        "ok": true,
        "health": if degraded { "degraded" } else { "healthy" },
        "sampled_at_ms": now_ms,
        "uptime_seconds": state.status.started.elapsed().as_secs(),
        "process": {
            "rss_bytes": (rss > 0).then_some(rss),
            "cpu_micros_total": (rss > 0).then(|| metrics.process_cpu_micros_total.load(Ordering::Relaxed)),
        },
        "server": server,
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
        "telemetry": telemetry,
        "coordination": telemetry.coordination,
        "recent_clients": recent_clients,
        "connected_machines": connected_machines,
        "repos": repos,
        "auth_summary": claims.map(|caller| auth_summary(&state.auth, caller)),
    })
}

fn is_loopback_bind(address: &str) -> bool {
    address
        .parse::<SocketAddr>()
        .is_ok_and(|address| address.ip().is_loopback())
}

/// `GET /v1/status` query: `?window=15m|1h|24h|7d|all` scopes the telemetry summary.
#[derive(Debug, Default, serde::Deserialize)]
struct StatusQuery {
    window: Option<String>,
}

async fn status(
    State(state): State<AppState>,
    headers: HeaderMap,
    query: Result<axum::extract::Query<StatusQuery>, axum::extract::rejection::QueryRejection>,
) -> Response {
    // `?window=` only scopes telemetry: a malformed query falls back to `all`, never a 400.
    let window = query
        .ok()
        .and_then(|axum::extract::Query(query)| query.window);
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
            let collect = move || status_snapshot(&state, claims.as_ref(), window.as_deref());
            match tokio::task::spawn_blocking(collect).await {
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
    let router = Router::new().route("/v1/status", get(status));
    #[cfg(feature = "experimental-ui")]
    let router = router
        .route("/favicon.svg", get(favicon))
        .route("/", get(dashboard))
        .route("/ui", get(dashboard));
    router
}

#[cfg(feature = "experimental-ui")]
const FAVICON_SVG: &str = include_str!("../../../assets/logo/sace-apollo-favicon-adaptive.svg");

#[cfg(feature = "experimental-ui")]
async fn dashboard() -> Response {
    (
        [
            (header::CONTENT_SECURITY_POLICY, crate::ui_v3::csp_header()),
            (header::CACHE_CONTROL, "no-store"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (header::REFERRER_POLICY, "no-referrer"),
        ],
        axum::response::Html(crate::ui_v3::rendered_html()),
    )
        .into_response()
}

#[cfg(feature = "experimental-ui")]
async fn favicon() -> Response {
    (
        [
            (header::CONTENT_TYPE, "image/svg+xml; charset=utf-8"),
            (header::CACHE_CONTROL, "public, max-age=3600"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        FAVICON_SVG,
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    #[cfg(feature = "experimental-ui")]
    use super::FAVICON_SVG;
    use super::{
        LIVE_AGENT_WINDOW_MS, MAX_RECENT_CLIENTS, StatusRuntime, collect_branches,
        collect_recent_commits, is_loopback_bind, merge_active_agents, summarize_telemetry,
        sync_state,
    };
    use crate::telemetry::MetricEvent;
    #[cfg(feature = "experimental-ui")]
    use crate::ui_v3::{csp_header, rendered_html, script_body};
    use sace_engine::ObjectStore;
    use sace_model::{Commit, Snapshot};
    use sace_store_sqlite::SqliteStore;
    #[cfg(feature = "experimental-ui")]
    use sha2::{Digest, Sha256};
    use std::collections::{BTreeMap, BTreeSet};

    #[cfg(feature = "experimental-ui")]
    fn base64_std(bytes: &[u8]) -> String {
        const TABLE: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
        for chunk in bytes.chunks(3) {
            let b0 = u32::from(chunk[0]);
            let b1 = chunk.get(1).copied().map_or(0, u32::from);
            let b2 = chunk.get(2).copied().map_or(0, u32::from);
            let triple = (b0 << 16) | (b1 << 8) | b2;
            out.push(char::from(TABLE[((triple >> 18) & 0x3f) as usize]));
            out.push(char::from(TABLE[((triple >> 12) & 0x3f) as usize]));
            if chunk.len() > 1 {
                out.push(char::from(TABLE[((triple >> 6) & 0x3f) as usize]));
            } else {
                out.push('=');
            }
            if chunk.len() > 2 {
                out.push(char::from(TABLE[(triple & 0x3f) as usize]));
            } else {
                out.push('=');
            }
        }
        out
    }

    fn metric(
        ts_ms: u64,
        repo: &str,
        tool: &str,
        ok: bool,
        duration_ms: u64,
        response_bytes: usize,
        truncated: bool,
    ) -> MetricEvent {
        MetricEvent {
            ts_ms,
            repo: repo.to_owned(),
            session_id: "sess-1".to_owned(),
            agent_id: "antigravity".to_owned(),
            client_name: None,
            tool: tool.to_owned(),
            ok,
            duration_ms,
            request_bytes: 120,
            response_bytes,
            truncated,
            error_code: (!ok).then(|| "conflict".to_owned()),
            branch: Some("main".to_owned()),
            staged_symbols: None,
            test_command: None,
            test_passed: None,
            ..MetricEvent::default()
        }
    }

    #[test]
    fn live_lease_labels_distinguish_workers_sharing_an_owner() {
        assert_eq!(StatusRuntime::lease_display_agent("shared", &[]), "shared");
        let mut labels = Vec::new();
        for label in ["sol-01", "sol_02.dev", "shared", "../other", ""] {
            let metadata = serde_json::to_vec(&serde_json::json!({
                "kind": "mcp",
                "display_sub_agent": label,
            }))
            .unwrap();
            labels.push(StatusRuntime::lease_display_agent("shared", &metadata));
        }
        assert_eq!(
            merge_active_agents(&labels, &[]),
            ["shared/sol-01", "shared/sol_02.dev", "shared"]
        );
        assert!(!StatusRuntime::valid_sub_agent("shared", &"a".repeat(49)));
    }

    #[cfg(feature = "experimental-ui")]
    #[test]
    fn dashboard_csp_matches_inline_script_sha256() {
        let rendered = rendered_html();
        assert_eq!(rendered.matches("<script>").count(), 1);
        let (_, after_start) = rendered
            .split_once("<script>")
            .expect("rendered dashboard must contain <script>");
        let (script, _) = after_start
            .split_once("</script>")
            .expect("rendered dashboard must close </script>");
        assert_eq!(script, script_body());
        let digest = Sha256::digest(script.as_bytes());
        let expected = format!("script-src 'sha256-{}'", base64_std(&digest));
        let csp = csp_header();
        assert!(
            csp.contains(&expected),
            "CSP must contain {expected}, got: {csp}"
        );
        assert!(
            csp.contains("img-src 'self'"),
            "CSP must permit self-hosted /favicon.svg"
        );
    }

    #[cfg(feature = "experimental-ui")]
    #[test]
    fn dashboard_template_has_no_raw_hex_colors() {
        let tokens = include_str!("../../../assets/design-tokens/tokens.css");
        let (before, after) = rendered_html()
            .split_once(tokens)
            .expect("canonical tokens");
        let template = [before, after].concat();
        let bytes = template.as_bytes();
        let mut i = 0;
        let mut found = Vec::new();
        while i < bytes.len() {
            if bytes[i] == b'#' {
                let start = i + 1;
                let mut end = start;
                while end < bytes.len() && bytes[end].is_ascii_hexdigit() {
                    end += 1;
                }
                let hex_len = end - start;
                let followed_by_word = end < bytes.len()
                    && (bytes[end].is_ascii_alphanumeric()
                        || bytes[end] == b'_'
                        || bytes[end] == b'-');
                if matches!(hex_len, 3 | 4 | 6 | 8) && !followed_by_word {
                    found.push(&template[i..end]);
                }
                i = end;
            } else {
                i += 1;
            }
        }
        assert!(
            found.is_empty(),
            "Dashboard assets must use canonical --sace-* tokens instead of raw hex literals: {found:?}"
        );
    }

    #[cfg(feature = "experimental-ui")]
    #[test]
    fn dashboard_renders_canonical_tokens_favicon_and_hash_login() {
        let rendered = rendered_html();
        assert!(!rendered.contains("/* __SACE_TOKENS_CSS__ */"));
        let (style, _) = rendered
            .split_once("</style>")
            .expect("dashboard must close </style>");
        assert!(style.contains(".branches-drawer"));
        assert!(rendered.contains("--sace-bg-canvas: #171B20"));
        assert!(rendered.contains("--sace-fg-primary: #F4EBD9"));
        assert!(rendered.contains("/favicon.svg"));
        assert!(rendered.contains("URLSearchParams(window.location.hash.slice(1)).get(\"token\")"));
        assert!(rendered.contains("window.history.replaceState"));
        assert!(FAVICON_SVG.trim_start().starts_with("<svg"));
        assert!(FAVICON_SVG.contains("#D86036"));
    }

    #[test]
    fn recent_clients_track_machines_per_agent_and_repo_bounded_and_scoped() {
        let runtime = StatusRuntime::new();
        runtime.record_client(
            "codex",
            "alpha",
            Some("mac-studio".into()),
            Some("localhost".into()),
            10,
        );
        runtime.record_client("codex", "alpha", None, Some("10.77.0.40".into()), 30);
        runtime.record_client("claude", "beta", None, Some("10.77.0.41".into()), 20);
        assert_eq!(
            runtime.client_machine("codex", "alpha").as_deref(),
            Some("mac-studio"),
            "a declared host survives later calls without the header"
        );
        assert_eq!(
            runtime.client_machine("claude", "beta").as_deref(),
            Some("10.77.0.41"),
            "the peer address is the fallback"
        );
        assert_eq!(runtime.client_machine("claude", "alpha"), None);
        let all = runtime.recent_clients(|_| true);
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].agent_id, "codex");
        assert_eq!(all[0].calls, 2);
        assert_eq!(all[0].last_seen_ms, 30);
        assert_eq!(all[0].ip.as_deref(), Some("10.77.0.40"));
        let scoped = runtime.recent_clients(|repo| repo == "beta");
        assert_eq!(scoped.len(), 1);
        assert_eq!(scoped[0].repo_id, "beta");
        for i in 0..(MAX_RECENT_CLIENTS as u64 + 5) {
            runtime.record_client(&format!("agent-{i}"), "alpha", None, None, 100 + i);
        }
        let bounded = runtime.recent_clients(|_| true);
        assert_eq!(bounded.len(), MAX_RECENT_CLIENTS);
        assert!(
            bounded.iter().all(|c| c.agent_id != "claude"),
            "oldest callers are evicted"
        );
    }

    #[cfg(feature = "experimental-ui")]
    #[test]
    fn dashboard_ships_two_tab_onboarding_machines_and_live_travelers() {
        for needle in [
            "id=\"add-tab-git\"",
            "From Git / GitHub",
            "Upload Local Folder",
            "id=\"add-url\"",
            "id=\"add-git-token\"",
            "Every 30 seconds",
            "Off (manual)",
            "Converts this Git repo into a SACE database on the server.",
            "Cloning from Git…",
            "Importing into SACE symbol graph…",
            "Connected machines &amp; agents",
            "recent_clients",
            "agent_hosts",
            "getPointAtLength",
            "requestAnimationFrame(frame)",
            "r: 7.5",
            "body.auth-locked .topbar",
            "--lane-0: var(--sace-terracotta-600)",
        ] {
            assert!(
                rendered_html().contains(needle),
                "dashboard is missing {needle}"
            );
        }
        for gone in [
            "id=\"add-import\"",
            "id=\"diff-modal\"",
            "id=\"tab-observatory\"",
        ] {
            assert!(
                !rendered_html().contains(gone),
                "dashboard still has {gone}"
            );
        }
    }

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

    #[test]
    fn summarize_telemetry_computes_tokens_percentiles_and_repo_scope() {
        let now_ms = 1_000_000;
        let events = vec![
            metric(
                now_ms - 10_000,
                "allowed",
                "search_symbols",
                true,
                5,
                400,
                false,
            ),
            metric(
                now_ms - 20_000,
                "allowed",
                "read_symbols",
                true,
                15,
                1600,
                true,
            ),
            metric(now_ms - 90_000, "allowed", "commit", true, 40, 800, false),
            metric(now_ms - 500_000, "allowed", "commit", false, 80, 400, false),
            metric(
                now_ms - 5_000,
                "private",
                "read_symbols",
                true,
                999,
                99999,
                false,
            ),
        ];

        let scoped = summarize_telemetry(&events, now_ms, None, &|repo| repo == "allowed");
        assert_eq!(scoped.window, "all");
        assert_eq!(scoped.all_time_calls, 4);
        assert_eq!(scoped.calls, 4);
        assert_eq!(scoped.ok, 3);
        assert_eq!(scoped.failed, 1);
        assert_eq!(scoped.truncated, 1);
        assert_eq!(scoped.commits, 1);
        assert_eq!(scoped.response_bytes, 3200);
        assert_eq!(scoped.estimated_tokens, 800);
        assert_eq!(scoped.recent_calls_per_min, 2);
        assert_eq!(scoped.recent_tokens, (400 + 1600 + 800) / 4);
        assert!(scoped.p50_ms <= scoped.p95_ms);
        assert!(scoped.avg_ms > 0.0);
        assert_eq!(scoped.tools.len(), 3);
        assert_eq!(scoped.tools[0].tool, "commit");
        assert_eq!(scoped.tools[0].calls, 2);
    }

    #[test]
    fn telemetry_counts_agent_instances_per_session_under_one_token() {
        let now_ms = 10 * 3_600_000;
        let mut events = Vec::new();
        for (index, session) in (0_u64..).zip([
            "a1b2c3d4e5f6",
            "0123456789ab",
            "ffeeddccbbaa",
            "5a5a5a5a5a5a",
        ]) {
            for call in 0..3_u64 {
                events.push(MetricEvent {
                    agent_id: "mac-t3".to_owned(),
                    session_id: session.to_owned(),
                    client_name: Some("claude-code".to_owned()),
                    ..metric(
                        now_ms - 60_000 + call + index,
                        "r",
                        "read_symbols",
                        true,
                        1,
                        10,
                        false,
                    )
                });
            }
        }
        let status = summarize_telemetry(&events, now_ms, Some("1h"), &|_| true);
        assert_eq!(status.agent_count, 4, "four subagents on one token");
        assert_eq!(status.identity_count, 1);
        assert_eq!(status.session_count, 4);
        assert_eq!(
            status.agents.len(),
            1,
            "per-agent rollup stays per identity"
        );

        // Legacy lines (no session id) still count: one instance per identity.
        let legacy: Vec<MetricEvent> = ["codex", "codex", "gemini"]
            .into_iter()
            .map(|agent| MetricEvent {
                agent_id: agent.to_owned(),
                session_id: String::new(),
                ..metric(now_ms - 1_000, "r", "head", true, 1, 10, false)
            })
            .collect();
        let status = summarize_telemetry(&legacy, now_ms, None, &|_| true);
        assert_eq!((status.agent_count, status.identity_count), (2, 2));
        let mut mixed = events;
        mixed.extend(legacy);
        let status = summarize_telemetry(&mixed, now_ms, None, &|_| true);
        assert_eq!((status.agent_count, status.identity_count), (6, 3));
        let json = serde_json::to_value(&status).unwrap();
        assert_eq!(json["agent_count"], 6);
        assert_eq!(json["identity_count"], 3);
    }

    #[test]
    fn telemetry_windows_segment_sessions_and_bucket_activity() {
        let minute = 60_000;
        let day = 86_400_000;
        let now_ms = 30 * day;
        let at = |ago: u64, agent: &str, session: &str, bytes: usize, ms: u64| MetricEvent {
            agent_id: agent.to_owned(),
            session_id: session.to_owned(),
            ..metric(
                now_ms - ago,
                "allowed",
                "read_symbols",
                true,
                ms,
                bytes,
                false,
            )
        };
        let events = vec![
            // One claude connection with two bursts 43 minutes apart: two sessions.
            at(50 * minute, "claude", "s1", 400, 10),
            at(48 * minute, "claude", "s1", 400, 20),
            at(5 * minute, "claude", "s1", 800, 30),
            // No session id: codex is segmented per (agent, repo) by the idle gap.
            at(10 * minute, "codex", "", 4_000, 5),
            at(9 * minute, "codex", "", 4_000, 7),
            // Inside `7d` / `all` only.
            at(3 * day, "gemini", "s9", 1_200, 50),
            // Inside `all` only.
            at(20 * day, "claude", "s0", 400, 1),
            // A repo the viewer cannot read never leaks into any window or all-time total.
            MetricEvent {
                repo: "private".to_owned(),
                ..at(minute, "spy", "x", 99_999, 1)
            },
        ];
        let allowed = |repo: &str| repo == "allowed";
        let close = |left: f64, right: f64| (left - right).abs() < 1e-9;

        let hour = summarize_telemetry(&events, now_ms, Some("1h"), &allowed);
        assert_eq!(hour.window, "1h");
        assert_eq!(hour.calls, 5);
        assert_eq!(hour.all_time_calls, 7);
        assert_eq!(hour.all_time_since_ms, Some(now_ms - 20 * day));
        assert_eq!(hour.since_ms, Some(now_ms - 50 * minute));
        assert_eq!(hour.until_ms, Some(now_ms - 5 * minute));
        assert_eq!(hour.agent_count, 2);
        assert_eq!(hour.session_count, 3, "claude 2 + codex 1");
        assert!(
            hour.avg_calls_per_session
                .is_some_and(|avg| close(avg, 5.0 / 3.0))
        );
        assert_eq!(hour.estimated_tokens, 9_600 / 4);
        assert_eq!(hour.avg_tokens_per_session, 2_400 / 3);
        assert_eq!(hour.agents.len(), 2);
        let claude = &hour.agents[0];
        assert_eq!(claude.agent, "claude");
        assert_eq!(claude.calls, 3);
        assert_eq!(claude.sessions, 2);
        assert!(
            claude
                .avg_calls_per_session
                .is_some_and(|avg| close(avg, 1.5))
        );
        assert_eq!(claude.estimated_tokens, 1_600 / 4);
        assert_eq!(claude.p50_ms, Some(20));
        assert_eq!(claude.last_seen_ms, now_ms - 5 * minute);
        let codex = &hour.agents[1];
        assert_eq!(
            (codex.agent.as_str(), codex.calls, codex.sessions),
            ("codex", 2, 1)
        );
        // Sixteen buckets tile the whole hour ending now and hold every call in it.
        assert_eq!(hour.buckets.len(), 16);
        assert_eq!(hour.buckets[0].ts_ms, now_ms - 60 * minute);
        assert_eq!(hour.bucket_ms, (60 * minute + 1).div_ceil(16));
        assert!(
            hour.buckets
                .windows(2)
                .all(|pair| pair[1].ts_ms - pair[0].ts_ms == hour.bucket_ms)
        );
        assert_eq!(hour.buckets.iter().map(|b| b.calls).sum::<usize>(), 5);
        assert_eq!(
            hour.buckets
                .iter()
                .map(|b| b.estimated_tokens)
                .sum::<usize>(),
            2_400
        );

        let quarter = summarize_telemetry(&events, now_ms, Some("15m"), &allowed);
        assert_eq!(quarter.window, "15m");
        assert_eq!(
            (quarter.calls, quarter.session_count, quarter.agent_count),
            (3, 2, 2)
        );

        let day_window = summarize_telemetry(&events, now_ms, Some(" 24H "), &allowed);
        assert_eq!(day_window.window, "24h", "trimmed and case-insensitive");
        assert_eq!(day_window.calls, 5);

        let week = summarize_telemetry(&events, now_ms, Some("7d"), &allowed);
        assert_eq!(
            (week.calls, week.session_count, week.agent_count),
            (6, 4, 3)
        );

        let all = summarize_telemetry(&events, now_ms, Some("all"), &allowed);
        assert_eq!(all.window, "all");
        // claude's `s0` and `s1` are two agent instances of one identity.
        assert_eq!((all.calls, all.session_count, all.agent_count), (7, 5, 4));
        assert_eq!(all.identity_count, 3);
        assert_eq!(hour.identity_count, 2);
        assert_eq!(all.agents[0].agent, "claude");
        assert_eq!(all.agents[0].sessions, 3, "s0 plus two s1 bursts");
        // `all` buckets span the first through the last matching call.
        assert_eq!(all.buckets.len(), 16);
        assert_eq!(all.buckets[0].ts_ms, now_ms - 20 * day);
        assert_eq!(all.buckets.iter().map(|b| b.calls).sum::<usize>(), 7);
        assert_eq!(
            all.buckets[15].calls, 5,
            "the last hour lands in the final bucket"
        );

        for bogus in [Some("bogus"), Some(""), Some("30m"), None] {
            let fallback = summarize_telemetry(&events, now_ms, bogus, &allowed);
            assert_eq!((fallback.window, fallback.calls), ("all", 7), "{bogus:?}");
        }

        // Exactly 15 idle minutes continue a session; one more millisecond splits it.
        let gap = vec![
            at(40 * minute, "a", "s", 4, 1),
            at(25 * minute, "a", "s", 4, 1),
            at(10 * minute - 1, "a", "s", 4, 1),
        ];
        assert_eq!(
            summarize_telemetry(&gap, now_ms, None, &|_| true).session_count,
            2
        );

        // No activity: `all` has no span to tile, fixed windows report empty buckets.
        let empty = summarize_telemetry(&[], now_ms, None, &allowed);
        assert!(empty.buckets.is_empty());
        assert_eq!(
            (empty.session_count, empty.agent_count, empty.bucket_ms),
            (0, 0, 0)
        );
        assert_eq!(
            empty.avg_calls_per_session, None,
            "no sessions: undefined, not 0"
        );
        assert_eq!((empty.calls_per_commit, empty.p50_ms), (None, None));
        assert_eq!(empty.avg_tokens_per_session, 0);
        let empty_hour = summarize_telemetry(&[], now_ms, Some("1h"), &allowed);
        assert_eq!(empty_hour.buckets.len(), 16);
        assert!(empty_hour.buckets.iter().all(|bucket| bucket.calls == 0));
    }

    #[test]
    fn recent_commit_window_is_one_hundred_and_flags_merges() {
        assert_eq!(super::MAX_RECENT_COMMITS, 100);
        let mut store = SqliteStore::open_in_memory(16).expect("in-memory sqlite");
        let snap = store
            .put_snapshot(Snapshot::from_maps(BTreeMap::new(), BTreeMap::new()))
            .expect("snapshot");
        let root = Commit::new(Vec::new(), snap.clone(), "setup", 0, BTreeSet::new());
        let root_id = store.put_commit(root).expect("root");
        let mut tip = root_id.clone();
        for i in 1..=120_u64 {
            let commit = Commit::new(vec![tip], snap.clone(), "codex", i, BTreeSet::new());
            tip = store.put_commit(commit).expect("commit");
        }
        let side = Commit::new(vec![root_id], snap.clone(), "claude", 121, BTreeSet::new());
        let side_id = store.put_commit(side).expect("side");
        let merge = Commit::new(vec![tip, side_id], snap, "codex", 122, BTreeSet::new());
        let merge_id = store.put_commit(merge).expect("merge");
        store.cas_ref("main", None, merge_id.clone()).expect("main");
        let recent = collect_recent_commits(&store, &store.list_refs());
        assert_eq!(recent.len(), 100);
        assert_eq!(recent[0].commit_id, merge_id);
        assert!(recent[0].is_merge);
        assert_eq!(recent.iter().filter(|commit| commit.is_merge).count(), 1);
    }

    #[test]
    fn collect_branches_and_recent_commits_orders_merges_and_refs() {
        let mut store = SqliteStore::open_in_memory(16).expect("in-memory sqlite");
        let snap = store
            .put_snapshot(Snapshot::from_maps(BTreeMap::new(), BTreeMap::new()))
            .expect("snapshot");

        let root = Commit::new(Vec::new(), snap.clone(), "setup", 0, BTreeSet::new())
            .with_meta(Some("root".to_owned()), Some(1000));
        let root_id = store.put_commit(root).expect("root commit");

        let feat = Commit::new(
            vec![root_id.clone()],
            snap.clone(),
            "claude",
            1,
            BTreeSet::from(["sym_a".to_owned(), "sym_b".to_owned()]),
        )
        .with_meta(Some("feat work".to_owned()), Some(2000));
        let feat_id = store.put_commit(feat).expect("feat commit");

        let upstream = Commit::new(
            vec![root_id.clone()],
            snap.clone(),
            "git-sync:abc",
            2,
            BTreeSet::from(["sym_c".to_owned()]),
        )
        .with_meta(Some("upstream".to_owned()), Some(2500));
        let upstream_id = store.put_commit(upstream).expect("upstream commit");

        let merged = Commit::new(
            vec![upstream_id.clone(), feat_id.clone()],
            snap,
            "antigravity",
            3,
            BTreeSet::from(["sym_a".to_owned(), "sym_b".to_owned(), "sym_c".to_owned()]),
        )
        .with_meta(Some("merge feat into main".to_owned()), Some(3000));
        let merged_id = store.put_commit(merged).expect("merge commit");

        store
            .cas_ref("origin-main", None, upstream_id.clone())
            .expect("origin-main ref");
        store
            .cas_ref("feat/demo", None, feat_id.clone())
            .expect("feat ref");
        store
            .cas_ref("main", None, merged_id.clone())
            .expect("main ref");

        let refs = store.list_refs();
        let branches = collect_branches(&refs, "origin-main");
        assert_eq!(branches.len(), 3);
        assert_eq!(branches[0].name, "main");
        assert!(branches[0].is_default);
        assert_eq!(branches[1].name, "origin-main");
        assert!(branches[1].is_tracking);
        assert_eq!(branches[2].name, "feat/demo");
        assert!(!branches[2].is_default && !branches[2].is_tracking);

        let recent = collect_recent_commits(&store, &refs);
        assert_eq!(recent.len(), 4);
        assert_eq!(recent[0].commit_id, merged_id);
        assert!(recent[0].is_merge);
        assert_eq!(recent[0].parents.len(), 2);
        assert_eq!(recent[0].changed_symbols, 3);
        assert_eq!(recent[3].commit_id, root_id);
        assert!(!recent[3].is_merge);

        let merged_agents = merge_active_agents(
            &["codex".to_owned(), "git-sync:abc".to_owned()],
            &[
                "antigravity".to_owned(),
                "codex".to_owned(),
                "git-sync:def".to_owned(),
            ],
        );
        assert_eq!(merged_agents, vec!["codex", "antigravity"]);
    }

    #[test]
    fn active_agents_are_only_open_leases_and_recently_seen_clients() {
        let now_ms = 10 * LIVE_AGENT_WINDOW_MS;
        let runtime = StatusRuntime::new();
        // Live within the window (the boundary itself still counts).
        runtime.record_client("codex", "alpha", None, None, now_ms - 1_000);
        runtime.record_client("claude", "alpha", None, None, now_ms - LIVE_AGENT_WINDOW_MS);
        // Stale: one millisecond past the window.
        runtime.record_client(
            "gemini",
            "alpha",
            None,
            None,
            now_ms - LIVE_AGENT_WINDOW_MS - 1,
        );
        // Git imports and other repos never count.
        runtime.record_client("git-sync:abc123", "alpha", None, None, now_ms);
        runtime.record_client("spy", "beta", None, None, now_ms);
        // The `shared` token is already represented by its `shared/sol-01` lease.
        runtime.record_client("shared", "alpha", None, None, now_ms - 2_000);
        let live = runtime.live_clients("alpha", now_ms);
        assert_eq!(live, ["codex", "shared", "claude"]);

        let leases = ["shared/sol-01".to_owned(), "git-sync:abc123".to_owned()];
        assert_eq!(
            merge_active_agents(&leases, &live),
            ["shared/sol-01", "codex", "claude"]
        );

        // An idle server: old committers and git-sync imports are history, not activity.
        let idle = StatusRuntime::new();
        idle.record_client("codex", "alpha", None, None, 0);
        assert!(idle.live_clients("alpha", now_ms).is_empty());
        assert!(merge_active_agents(&[], &idle.live_clients("alpha", now_ms)).is_empty());
    }

    #[test]
    fn main_tip_older_than_the_recent_window_is_kept_as_the_trunk_anchor() {
        let mut store = SqliteStore::open_in_memory(16).expect("in-memory sqlite");
        let snap = store
            .put_snapshot(Snapshot::from_maps(BTreeMap::new(), BTreeMap::new()))
            .expect("snapshot");
        let root = Commit::new(Vec::new(), snap.clone(), "setup", 0, BTreeSet::new())
            .with_meta(Some("root".to_owned()), Some(1000));
        let main_id = store.put_commit(root).expect("root commit");
        store
            .cas_ref("main", None, main_id.clone())
            .expect("main ref");
        let mut parent = main_id.clone();
        for i in 1..=(super::MAX_RECENT_COMMITS as u64 + 6) {
            let commit = Commit::new(vec![parent], snap.clone(), "codex", i, BTreeSet::new())
                .with_meta(Some(format!("feat {i}")), Some(1000 + i * 10));
            parent = store.put_commit(commit).expect("feature commit");
        }
        store.cas_ref("feat/long", None, parent).expect("feat ref");
        let refs = store.list_refs();
        let mut recent = collect_recent_commits(&store, &refs);
        assert_eq!(recent.len(), super::MAX_RECENT_COMMITS);
        assert!(!recent.iter().any(|c| c.commit_id == main_id));
        super::append_trunk_anchor(&store, &refs, &mut recent);
        assert_eq!(recent.len(), super::MAX_RECENT_COMMITS + 1);
        assert_eq!(
            recent.last().map(|c| c.commit_id.as_str()),
            Some(main_id.as_str())
        );
        super::append_trunk_anchor(&store, &refs, &mut recent);
        assert_eq!(
            recent.len(),
            super::MAX_RECENT_COMMITS + 1,
            "the anchor is idempotent"
        );
    }
}

#[cfg(test)]
mod session_agent_tests {
    use super::{
        LIVE_AGENT_WINDOW_MS, StatusRuntime, connected_machines, merge_active_agents,
        summarize_telemetry,
    };
    use crate::auth::{AgentClaims, Role};
    use crate::mcp_http::{McpBackend, McpEnv, McpSessionSeen, SESSION_HEADER, router};
    use crate::session_token::session_tag;
    use crate::telemetry::MetricEvent;
    use axum::Router;
    use axum::body::Body;
    use axum::http::{Method, Request, StatusCode, header};
    use serde_json::{Value, json};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};
    use tower::ServiceExt;

    const REPO: &str = "demo";
    const TOKEN: &str = "t-mac";
    const IDENTITY: &str = "mac-t3";

    /// Answers every request with a successful, `begin_tx`-shaped tool response.
    struct StubBackend;

    impl McpBackend for StubBackend {
        fn handle_jsonrpc(&self, _session_key: &str, msg: &Value) -> Option<Value> {
            let id = msg.get("id")?.clone();
            let body = json!({ "ok": true, "result": { "tx_id": 41 } });
            Some(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": { "content": [{ "type": "text", "text": body.to_string() }] },
            }))
        }
    }

    /// One Bearer token (`mac-t3`) whose verified sessions land in a real [`StatusRuntime`].
    #[derive(Clone)]
    struct RecordingEnv {
        status: Arc<StatusRuntime>,
        clock: Arc<AtomicU64>,
    }

    impl McpEnv for RecordingEnv {
        fn authenticate(&self, bearer_token: &str) -> Option<AgentClaims> {
            (bearer_token == TOKEN).then(|| AgentClaims {
                agent_id: IDENTITY.to_owned(),
                role: Role::Commit,
                repos: vec!["*".to_owned()],
                allow_paths: Vec::new(),
                deny_paths: Vec::new(),
                allow_protected: false,
            })
        }
        fn repo_backend(&self, repo_id: &str) -> Option<Arc<dyn McpBackend>> {
            let backend: Arc<dyn McpBackend> = Arc::new(StubBackend);
            (repo_id == REPO).then_some(backend)
        }
        fn now_ms(&self) -> u64 {
            self.clock.load(Ordering::Relaxed)
        }
        fn record_mcp_session(&self, seen: &McpSessionSeen<'_>) {
            self.status.record_session_client(seen);
        }
        /// The stub backend answers raw canonical tools: opt out of the enforced `sgp` default.
        fn tool_profile(&self) -> sace_mcp::ToolProfile {
            sace_mcp::ToolProfile::Core
        }
    }

    /// `POST /v1/repos/demo/mcp` as the request middleware sees it: the bare token identity is
    /// recorded (with its machine) BEFORE the MCP handler runs.
    async fn post(
        app: &Router,
        status: &StatusRuntime,
        now_ms: u64,
        session: Option<&str>,
        body: &Value,
    ) -> Option<String> {
        status.record_client(
            IDENTITY,
            REPO,
            Some("mac-studio".into()),
            Some("localhost".into()),
            now_ms,
        );
        let mut req = Request::builder()
            .method(Method::POST)
            .uri(format!("/v1/repos/{REPO}/mcp"))
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::ACCEPT, "application/json")
            .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"));
        if let Some(session) = session {
            req = req.header(SESSION_HEADER, session);
        }
        let resp = app
            .clone()
            .oneshot(req.body(Body::from(body.to_string())).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        resp.headers()
            .get(SESSION_HEADER)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned)
    }

    fn tool_call(tool: &str, args: &Value) -> Value {
        json!({
            "jsonrpc": "2.0", "id": 2, "method": "tools/call",
            "params": { "name": tool, "arguments": args },
        })
    }

    #[tokio::test]
    async fn three_mcp_sessions_on_one_token_are_three_live_agents_on_one_machine() {
        let status = Arc::new(StatusRuntime::new());
        let clock = Arc::new(AtomicU64::new(10 * LIVE_AGENT_WINDOW_MS));
        let app = router::<RecordingEnv>().with_state(RecordingEnv {
            status: status.clone(),
            clock: clock.clone(),
        });
        let now = || clock.load(Ordering::Relaxed);
        let initialize = json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": { "protocolVersion": "2025-03-26", "capabilities": {},
                        "clientInfo": { "name": "  claude-code ", "version": "1" } },
        });
        let mut sessions = Vec::new();
        for _ in 0..3 {
            let session = post(&app, &status, now(), None, &initialize).await;
            sessions.push(session.expect("initialize assigns Mcp-Session-Id"));
        }
        // Session 0 names its tx, session 1 opens an unnamed one, session 2 only reads.
        let named = tool_call(
            "begin_tx",
            &json!({ "ref": "main", "agent_id": "worker-a" }),
        );
        post(&app, &status, now(), Some(&sessions[0]), &named).await;
        let unnamed = tool_call("begin_tx", &json!({ "ref": "main" }));
        post(&app, &status, now(), Some(&sessions[1]), &unnamed).await;
        let read = tool_call("read_symbol", &json!({ "symbol_id": "sym_x" }));
        post(&app, &status, now(), Some(&sessions[2]), &read).await;

        let live = status.live_clients(REPO, now());
        assert_eq!(live.len(), 3, "{live:?}");
        assert!(live.contains(&"mac-t3/worker-a".to_owned()), "{live:?}");
        let short = &session_tag(&sessions[2])[..6];
        assert!(
            live.contains(&format!("mac-t3/claude-code · {short}")),
            "{live:?}"
        );
        // Open leases as `lease_display_agent` labels them: one named, one unnamed.
        let leases = ["mac-t3/worker-a".to_owned(), IDENTITY.to_owned()];
        let active = merge_active_agents(&leases, &live);
        assert_eq!(active.len(), 3, "{active:?}");

        let recent = status.recent_clients(|_| true);
        assert_eq!(
            recent.len(),
            3,
            "the bare identity row folds into its sessions"
        );
        assert!(
            recent.iter().all(|row| row.agent_id == IDENTITY),
            "`agent_id` keeps meaning the Bearer identity"
        );
        let machines = connected_machines(&recent, now());
        assert_eq!(machines.len(), 1);
        assert_eq!(machines[0].machine, "mac-studio");
        assert_eq!(machines[0].agent_count, 3);
        assert_eq!(
            status.client_machine(IDENTITY, REPO).as_deref(),
            Some("mac-studio")
        );

        // Only the 12-hex tag is ever exposed, never the signed `Mcp-Session-Id`.
        let exposed = json!({
            "recent_clients": recent,
            "connected_machines": machines,
            "active_agents": active,
        })
        .to_string();
        for raw in &sessions {
            assert!(!exposed.contains(raw.as_str()));
            assert!(exposed.contains(&format!("\"session_id\":\"{}\"", session_tag(raw))));
        }

        // Every lease closed and more than five idle minutes later: nobody is active.
        clock.fetch_add(LIVE_AGENT_WINDOW_MS + 1, Ordering::Relaxed);
        let live = status.live_clients(REPO, now());
        assert!(live.is_empty(), "{live:?}");
        assert!(merge_active_agents(&[], &live).is_empty());
        let machines = connected_machines(&status.recent_clients(|_| true), now());
        assert_eq!(machines.len(), 1);
        assert_eq!(machines[0].agent_count, 0);
    }

    #[test]
    fn eight_sessions_sharing_a_token_count_as_eight_agents() {
        let status = StatusRuntime::new();
        let now_ms = 10 * LIVE_AGENT_WINDOW_MS;
        status.record_client(IDENTITY, REPO, Some("mac".into()), None, now_ms);
        let tags: Vec<String> = (0..8)
            .map(|i| session_tag(&format!("s1.raw-{i}")))
            .collect();
        for tag in &tags {
            status.record_session_client(&McpSessionSeen {
                repo_id: REPO,
                agent_id: IDENTITY,
                session_tag: tag,
                client_name: Some("claude-code"),
                tx_label: None,
                now_ms,
            });
        }
        let live = status.live_clients(REPO, now_ms);
        assert_eq!(live.len(), 8, "{live:?}");
        assert_eq!(merge_active_agents(&[IDENTITY.to_owned()], &live).len(), 8);
        let machines = connected_machines(&status.recent_clients(|_| true), now_ms);
        assert_eq!((machines.len(), machines[0].agent_count), (1, 8));
        // Three name their tx alike: still three agents, and their shared lease is no fourth.
        for tag in &tags[..3] {
            status.record_session_client(&McpSessionSeen {
                repo_id: REPO,
                agent_id: IDENTITY,
                session_tag: tag,
                client_name: None,
                tx_label: Some("worker"),
                now_ms,
            });
        }
        let live = status.live_clients(REPO, now_ms);
        assert_eq!(live.len(), 8, "{live:?}");
        let named = live
            .iter()
            .filter(|label| label.starts_with("mac-t3/worker · "))
            .count();
        assert_eq!(named, 3, "{live:?}");
        let leases = ["mac-t3/worker".to_owned(), IDENTITY.to_owned()];
        assert_eq!(merge_active_agents(&leases, &live).len(), 8);
        let machines = connected_machines(&status.recent_clients(|_| true), now_ms);
        assert_eq!(machines[0].agent_count, 8);
        // Plain REST traffic from another token with no sessions still counts once.
        status.record_client("codex", REPO, None, Some("10.0.0.9".into()), now_ms);
        assert_eq!(status.live_clients(REPO, now_ms).len(), 9);
    }

    #[test]
    fn a_session_spanning_the_telemetry_upgrade_counts_once() {
        let raw = "s1.raw-upgrade";
        let legacy = sace_model::sha256_hex(raw.as_bytes());
        let tag = session_tag(raw);
        assert!(
            legacy.starts_with(&tag),
            "the tag is the legacy hash's prefix"
        );
        let event = |ts_ms: u64, session_id: String| MetricEvent {
            ts_ms,
            repo: REPO.to_owned(),
            session_id,
            agent_id: IDENTITY.to_owned(),
            client_name: None,
            tool: "head".to_owned(),
            ok: true,
            duration_ms: 1,
            request_bytes: 1,
            response_bytes: 1,
            truncated: false,
            error_code: None,
            branch: None,
            staged_symbols: None,
            test_command: None,
            test_passed: None,
            ..MetricEvent::default()
        };
        let events = [event(1_000, legacy), event(2_000, tag)];
        let status = summarize_telemetry(&events, 3_000, None, &|_| true);
        assert_eq!(
            (
                status.agent_count,
                status.identity_count,
                status.session_count
            ),
            (1, 1, 1)
        );
    }
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum RepoPolicyRule {
    ForbidImport(sace_model::policy::ForbidImportRule),
    ForbidPattern(sace_model::policy::ForbidPatternRule),
}

#[derive(Serialize)]
struct RepoPolicySummary {
    has_policy: bool,
    protected_paths: Vec<String>,
    deny_delete_symbol_kinds: Vec<String>,
    deny_test_weakening: bool,
    rules: Vec<RepoPolicyRule>,
}

fn repo_policy_summary(store: &SqliteStore) -> Option<RepoPolicySummary> {
    let policy = sace_mcp::repo_config::snapshot::load_at_ref(store, TARGET_REF)
        .ok()??
        .policy;
    Some(RepoPolicySummary {
        has_policy: policy != sace_model::RepoPolicy::default(),
        protected_paths: policy.protected_paths,
        deny_delete_symbol_kinds: policy.deny_delete_symbol_kinds,
        deny_test_weakening: policy.deny_test_weakening,
        rules: policy
            .forbid_imports
            .into_iter()
            .map(RepoPolicyRule::ForbidImport)
            .chain(
                policy
                    .forbid_patterns
                    .into_iter()
                    .map(RepoPolicyRule::ForbidPattern),
            )
            .collect(),
    })
}

#[derive(Serialize)]
struct AuthSummary<'a> {
    caller_agent_id: &'a str,
    caller_role: Role,
    active_tokens_count: usize,
    tokens: Vec<crate::auth::TokenMetadataSummary>,
}

fn auth_summary<'a>(auth: &crate::auth::TokenStore, caller: &'a AgentClaims) -> AuthSummary<'a> {
    let (active_tokens_count, tokens) = if caller.role == Role::Admin {
        let tokens = auth.list_metadata();
        (tokens.len(), tokens)
    } else {
        (
            auth.active_token_count(),
            vec![crate::auth::TokenMetadataSummary::from(caller.clone())],
        )
    };
    AuthSummary {
        caller_agent_id: &caller.agent_id,
        caller_role: caller.role,
        active_tokens_count,
        tokens,
    }
}

#[cfg(test)]
#[tokio::test]
async fn status_policy_and_auth_are_scoped_and_secret_free()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::ServerConfig;
    use crate::auth::{ALL_REPOS, TokenStore};
    use crate::metrics::ServerMetrics;
    use crate::registry::{RegistryConfig, RepoRegistry};
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use http_body_util::BodyExt as _;
    use sace_adapter_text::TextAdapter;
    use sace_mcp::SystemClock;
    use sace_model::Snapshot;
    use std::sync::Arc;
    use tower::ServiceExt as _;

    async fn get_status(
        router: &Router,
        token: Option<&str>,
    ) -> Result<Value, Box<dyn std::error::Error>> {
        let mut request = Request::builder().uri("/v1/status");
        if let Some(token) = token {
            request = request.header(header::AUTHORIZATION, format!("Bearer {token}"));
        }
        let response = router.clone().oneshot(request.body(Body::empty())?).await?;
        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await?.to_bytes();
        Ok(serde_json::from_slice(&body)?)
    }

    struct Scratch(PathBuf);
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    let data_dir =
        std::env::temp_dir().join(format!("sace-status-policy-auth-{}", std::process::id()));
    std::fs::create_dir(&data_dir)?;
    let scratch = Scratch(data_dir);
    let registry = RepoRegistry::open(
        RegistryConfig::new(scratch.0.clone()),
        Arc::new(SystemClock),
    )?;
    let config = r#"
[policy]
protected_paths = ["infra/**"]
deny_delete_symbol_kinds = ["function"]
deny_test_weakening = true

[[policy.forbid_imports]]
id = "ui-boundary"
from = ["ui/**"]
to = ["server/private"]

[[policy.forbid_patterns]]
id = "no-debug"
paths = ["src/**"]
exclude = ["src/test/**"]
patterns = ["debug!"]
"#;
    for (repo, config) in [
        ("absent", None),
        ("invalid", Some("[policy")),
        ("policy", Some(config)),
    ] {
        let entry = registry.new_entry(repo, None, Vec::new())?;
        let snapshot = match config {
            None => Snapshot::from_maps(BTreeMap::new(), BTreeMap::new()),
            Some(config) => {
                let (container, symbols) =
                    TextAdapter::build_file("sace.toml", config, "sace_toml");
                Snapshot::from_maps(
                    symbols
                        .into_iter()
                        .map(|symbol| (symbol.symbol_id.clone(), symbol))
                        .collect(),
                    BTreeMap::from([(container.container_id.clone(), container)]),
                )
            }
        };
        SqliteStore::open(&entry.db_path, 16)?.ensure_root(snapshot, TARGET_REF)?;
        registry.register_repo(entry)?;
    }

    let auth = Arc::new(TokenStore::new());
    let admin = auth.mint_token("admin", Role::Admin, vec![ALL_REPOS.to_owned()])?;
    let reader = auth.mint_token("shared", Role::Read, vec!["policy".to_owned()])?;
    let writer = auth.mint_scoped_token(
        "shared",
        Role::Commit,
        vec!["invalid".to_owned()],
        vec!["src/**".to_owned()],
        vec!["src/private/**".to_owned()],
        false,
    )?;
    let retired = auth.mint_token("retired", Role::Read, vec![ALL_REPOS.to_owned()])?;
    auth.revoke_token(&retired.token_id)?;
    let router = routes().with_state(AppState::new(
        ServerConfig {
            bind_addr: "127.0.0.1:8080".to_owned(),
            data_dir: scratch.0.clone(),
            ..ServerConfig::default()
        },
        Arc::clone(&auth),
        Arc::new(registry),
        Arc::new(ServerMetrics::new()),
    ));

    let admin_status = get_status(&router, Some(&admin.token)).await?;
    assert_eq!(admin_status["repos"][0]["repo_id"], "absent");
    assert_eq!(admin_status["repos"][0].get("policy"), Some(&Value::Null));
    assert_eq!(admin_status["repos"][1]["repo_id"], "invalid");
    assert_eq!(admin_status["repos"][1].get("policy"), Some(&Value::Null));
    assert_eq!(admin_status["repos"][2]["repo_id"], "policy");
    assert_eq!(
        admin_status["repos"][2]["policy"],
        json!({
            "has_policy": true,
            "protected_paths": ["infra/**"],
            "deny_delete_symbol_kinds": ["function"],
            "deny_test_weakening": true,
            "rules": [
                {"id": "ui-boundary", "kind": "forbid_import", "from": ["ui/**"], "to": ["server/private"]},
                {"id": "no-debug", "kind": "forbid_pattern", "paths": ["src/**"], "exclude": ["src/test/**"], "patterns": ["debug!"]},
            ],
        })
    );

    let admin_summary = &admin_status["auth_summary"];
    assert_eq!(admin_summary["caller_agent_id"], "admin");
    assert_eq!(admin_summary["caller_role"], "admin");
    assert_eq!(admin_summary["active_tokens_count"], 3);
    let mut tokens = admin_summary["tokens"].as_array().unwrap().clone();
    tokens.sort_by_key(|entry| entry["role"].as_str().unwrap_or_default().to_owned());
    let reader_metadata = json!({
        "agent_id": "shared",
        "role": "read",
        "repos": ["policy"],
        "allowed_paths": [],
        "denied_paths": [],
    });
    assert_eq!(
        tokens,
        [
            json!({"agent_id": "admin", "role": "admin", "repos": ["*"], "allowed_paths": [], "denied_paths": []}),
            json!({"agent_id": "shared", "role": "commit", "repos": ["invalid"], "allowed_paths": ["src/**"], "denied_paths": ["src/private/**"]}),
            reader_metadata.clone(),
        ]
    );

    let serialized = admin_summary.to_string();
    for minted in [&admin, &reader, &writer, &retired] {
        assert!(!serialized.contains(&minted.token));
        assert!(!serialized.contains(&minted.token_id));
    }
    for record in auth.list_tokens() {
        assert!(!serialized.contains(&record.sha256));
    }

    let reader_status = get_status(&router, Some(&reader.token)).await?;
    assert_eq!(reader_status["repos"].as_array().map(Vec::len), Some(1));
    assert_eq!(reader_status["repos"][0]["repo_id"], "policy");
    assert_eq!(
        reader_status["auth_summary"],
        json!({
            "caller_agent_id": "shared",
            "caller_role": "read",
            "active_tokens_count": 3,
            "tokens": [reader_metadata],
        })
    );
    assert_eq!(
        get_status(&router, None).await?.get("auth_summary"),
        Some(&Value::Null)
    );
    Ok(())
}

#[derive(Clone, Default, Serialize)]
struct CoordinationStatus {
    unique_sessions: usize,
    ttfc_p50_ms: Option<u64>,
    clean_rebase_rate: Option<f64>,
    sibling_reuse_rate: Option<f64>,
    written_symbols_p50: Option<u64>,
    sgp_calls: usize,
    sgp_first_try_valid_rate: Option<f64>,
    auto_rebase_saves: Option<usize>,
    seam_smell_rate: Option<f64>,
    in_flight_overlap_warnings: Option<usize>,
}

fn coordination_status(
    events: &[MetricEvent],
    report: &telemetry::StatsReport,
) -> CoordinationStatus {
    let score = &report.coordination;
    let unique_sessions = if score.unique_sessions > 0 {
        score.unique_sessions
    } else {
        events
            .iter()
            .filter(|event| !event.session_id.is_empty())
            .map(|event| telemetry_session_key(&event.session_id))
            .collect::<BTreeSet<_>>()
            .len()
    };
    CoordinationStatus {
        unique_sessions,
        ttfc_p50_ms: score.ttfc_p50_ms,
        clean_rebase_rate: score.clean_rebase_rate,
        sibling_reuse_rate: score.sibling_reuse_rate,
        written_symbols_p50: score.written_symbols_p50,
        sgp_calls: score.sgp_calls,
        sgp_first_try_valid_rate: score.sgp_first_try_valid_rate,
        auto_rebase_saves: (score.auto_rebase_saves > 0
            || score.sgp_calls > 0
            || score.clean_rebases > 0)
            .then_some(score.auto_rebase_saves),
        seam_smell_rate: score.seam_smell_rate,
        in_flight_overlap_warnings: (score.in_flight_overlap_warnings > 0
            || score.sessions_with_commits > 0
            || score.sgp_calls > 0)
            .then_some(score.in_flight_overlap_warnings),
    }
}
