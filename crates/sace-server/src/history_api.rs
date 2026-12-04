//! History & Merge Browser backend (dashboard v4).
//!
//! * `GET /v1/repos/{repo}/commits` with `cursor`, `branch` or `include_merged`: the WHOLE SACE
//!   commit DAG reachable from every ref (or from one branch), newest first by
//!   `(seq, timestamp_ms, commit_id)`, paginated, with merge detection, per-commit branch hints
//!   and the branches merged back into `main` or into each other. Without any of those keys the
//!   route keeps its legacy `log_commits` contract ([`crate::rest::commits`]).
//! * `GET /v1/repos/{repo}/git/commits`: read-only `git log` of the host checkout, paginated all
//!   the way to the initial commit, plus the local and `origin` branch heads.
//! * `GET /v1/repos/{repo}/git/commits/{sha}/diff`: one historical Git commit as a structured diff
//!   for the Diff Inspector.
//!
//! Git always runs as an argv (never a shell) on a blocking thread: refs and SHAs are validated
//! first, revisions follow `--end-of-options`, prompts / optional locks / external diff and
//! textconv drivers are disabled, and every call has a timeout and an output byte cap.

use crate::AppState;
use crate::auth::{AgentClaims, Role};
use crate::registry::RegistryError;
use crate::rest::{RestBackend, RestError, authorize};
use axum::Json;
use axum::extract::rejection::{PathRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use sace_engine::ObjectStore;
use serde::Deserialize;
use serde_json::{Value, json};
use std::any::Any;
use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io::Read;
use std::path::{Path as FsPath, PathBuf};
use std::process::{Child, ExitStatus, Stdio};
use std::time::Duration;

/// Default page size of both history endpoints.
const DEFAULT_LIMIT: usize = 100;

/// Largest accepted page size (`limit` is clamped to `1..=MAX_LIMIT`).
const MAX_LIMIT: usize = 500;

/// Upper bound of SACE commits loaded for one history view (memory guard).
const MAX_DAG_COMMITS: usize = 200_000;

/// Refs checked as merge targets by the ancestry scan (`main` first).
const MAX_ANCESTRY_TARGETS: usize = 64;

/// Git branch heads reported by `git/commits`.
const MAX_GIT_BRANCHES: usize = 60;

/// Output cap of `git log` / `git for-each-ref`.
const MAX_GIT_LIST_BYTES: usize = 4 * 1024 * 1024;

/// Output cap of `git show` (the diff is flagged `truncated` past it).
const MAX_DIFF_BYTES: usize = 512 * 1024;

/// Captured `stderr` of a failing Git command.
const MAX_STDERR_BYTES: usize = 16 * 1024;

/// Wall budget of one Git command; it is killed past it.
const GIT_TIMEOUT: Duration = Duration::from_secs(20);

/// Longest accepted `git_ref`.
const MAX_GIT_REF_LEN: usize = 256;

/// Query keys that select the full-DAG view of `/commits` (otherwise: legacy `log_commits`).
const DAG_VIEW_KEYS: [&str; 3] = ["cursor", "branch", "include_merged"];

/// The protected default branch: listed first, preferred as merge target and branch hint.
const MAIN_REF: &str = "main";

/// `git log` record: sha, parents, author, committer time, subject, decorations.
const GIT_LOG_FORMAT: &str = "--format=%H%x1f%P%x1f%an%x1f%ct%x1f%s%x1f%D";

/// `git show` header: sha, parents, author, committer time, subject, body, then `0x1e`.
const GIT_SHOW_FORMAT: &str = "--format=%H%x1f%P%x1f%an%x1f%ct%x1f%s%x1f%b%x1e";

/// Query of the full-DAG view of `GET /v1/repos/{repo}/commits`.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct HistoryQuery {
    limit: Option<u64>,
    /// Offset (`"100"`) or the `commit_id` of the last row already shown.
    cursor: Option<String>,
    /// Restrict the walk to one SACE ref (default: every ref).
    branch: Option<String>,
    /// Include `merged_branches` (default `true`).
    include_merged: Option<bool>,
}

/// Query of `GET /v1/repos/{repo}/git/commits`.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct GitLogQuery {
    limit: Option<u64>,
    /// Offset into the `git log` of `git_ref`.
    cursor: Option<String>,
    #[serde(alias = "ref")]
    git_ref: Option<String>,
}

/// One SACE commit as the history browser needs it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DagCommit {
    commit_id: String,
    parents: Vec<String>,
    seq: u64,
    agent_id: String,
    timestamp_ms: Option<u64>,
    message: Option<String>,
    written_symbols: usize,
}

impl From<sace_model::Commit> for DagCommit {
    fn from(commit: sace_model::Commit) -> Self {
        Self {
            written_symbols: commit.written_symbols.len(),
            commit_id: commit.commit_id,
            parents: commit.parents,
            seq: commit.seq,
            agent_id: commit.agent_id,
            timestamp_ms: commit.timestamp_ms,
            message: commit.message,
        }
    }
}

impl DagCommit {
    /// Parse one `log_commits` tool row (the fallback for non-registry backends).
    fn from_summary(row: &Value) -> Option<Self> {
        Some(Self {
            commit_id: row["commit_id"].as_str()?.to_owned(),
            parents: row["parents"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect(),
            seq: row["seq"].as_u64().unwrap_or_default(),
            agent_id: row["agent_id"].as_str().unwrap_or_default().to_owned(),
            timestamp_ms: row["timestamp_ms"].as_u64(),
            message: row["message"].as_str().map(str::to_owned),
            written_symbols: row["written_symbols"]
                .as_u64()
                .and_then(|n| usize::try_from(n).ok())
                .unwrap_or_default(),
        })
    }

    fn is_merge(&self) -> bool {
        self.parents.len() > 1
    }

    fn sort_key(&self) -> (u64, u64, &str) {
        (
            self.seq,
            self.timestamp_ms.unwrap_or_default(),
            self.commit_id.as_str(),
        )
    }
}

/// A branch that was merged into another branch (by a merge commit or a fast-forward).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MergedBranch {
    name: String,
    merge_commit_id: Option<String>,
    target_branch: Option<String>,
    source_tip: String,
    timestamp_ms: Option<u64>,
    /// `merge_commit` or `fast_forward`.
    via: &'static str,
}

impl MergedBranch {
    fn to_json(&self) -> Value {
        json!({
            "name": self.name,
            "merge_commit_id": self.merge_commit_id,
            "target_branch": self.target_branch,
            "source_tip": self.source_tip,
            "timestamp_ms": self.timestamp_ms,
            "via": self.via,
        })
    }
}

/// Derived labels of a walked DAG.
#[derive(Debug, Default)]
pub(crate) struct DagAnalysis {
    /// `commit_id` -> ref names pointing at it (`main` first).
    refs_at: BTreeMap<String, Vec<String>>,
    /// `commit_id` -> the branch whose first-parent chain owns it.
    branch_hint: BTreeMap<String, String>,
    /// Merge `commit_id` -> name of the branch it merged in.
    merge_source: BTreeMap<String, String>,
    merged_branches: Vec<MergedBranch>,
}

/// A walked, ordered and analyzed SACE history.
#[derive(Debug)]
pub(crate) struct DagView {
    /// Newest first.
    commits: Vec<DagCommit>,
    refs: BTreeMap<String, String>,
    analysis: DagAnalysis,
    /// The walk stopped at [`MAX_DAG_COMMITS`].
    truncated: bool,
}

/// `GET /v1/repos/{repo}/commits`: the full SACE DAG view when `cursor`, `branch` or
/// `include_merged` is present, the legacy `log_commits` forwarding otherwise.
pub(crate) async fn repo_commits<B: RestBackend>(
    State(backend): State<B>,
    headers: HeaderMap,
    path: Result<Path<String>, PathRejection>,
    uri: Uri,
) -> Result<Response, RestError> {
    if !wants_dag_view(uri.query()) {
        return crate::rest::commits(State(backend), headers, path, Query::try_from_uri(&uri))
            .await;
    }
    let Path(repo_id) = path.map_err(|e| invalid_path(&e))?;
    let claims = authorize(&backend, &headers, Role::Read, Some(&repo_id))?;
    let Query(query) = Query::<HistoryQuery>::try_from_uri(&uri).map_err(|e| invalid_query(&e))?;
    let limit = clamp_limit(query.limit);
    let include_merged = query.include_merged.unwrap_or(true);
    let branch = query
        .branch
        .map(|b| b.trim().to_owned())
        .filter(|b| !b.is_empty());
    let cursor = query.cursor;
    let body = run_blocking(move || {
        let view = load_dag(&backend, &claims, &repo_id, branch.as_deref())?;
        let start = page_start(cursor.as_deref(), &view.commits)?;
        Ok(history_page(&repo_id, &view, start, limit, include_merged))
    })
    .await?;
    Ok(ok_json(body))
}

/// `GET /v1/repos/{repo}/git/commits`: paginated read-only `git log` of the host checkout.
pub(crate) async fn repo_git_commits<B: RestBackend>(
    State(backend): State<B>,
    headers: HeaderMap,
    path: Result<Path<String>, PathRejection>,
    query: Result<Query<GitLogQuery>, QueryRejection>,
) -> Result<Response, RestError> {
    let Path(repo_id) = path.map_err(|e| invalid_path(&e))?;
    authorize(&backend, &headers, Role::Read, Some(&repo_id))?;
    let Query(query) = query.map_err(|e| invalid_query(&e))?;
    let limit = clamp_limit(query.limit);
    let offset = parse_offset(query.cursor.as_deref())?;
    let git_ref = query
        .git_ref
        .map(|r| r.trim().to_owned())
        .filter(|r| !r.is_empty())
        .unwrap_or_else(|| "HEAD".to_owned());
    validate_git_ref(&git_ref)?;
    let body = run_blocking(move || match git_checkout(&backend, &repo_id)? {
        Some(dir) => git_log_page(&dir, &repo_id, &git_ref, offset, limit),
        None => Ok(no_git_body(&repo_id, &git_ref)),
    })
    .await?;
    Ok(ok_json(body))
}

/// `GET /v1/repos/{repo}/git/commits/{sha}/diff`: one Git commit as a structured diff.
pub(crate) async fn repo_git_commit_diff<B: RestBackend>(
    State(backend): State<B>,
    headers: HeaderMap,
    path: Result<Path<(String, String)>, PathRejection>,
) -> Result<Response, RestError> {
    let Path((repo_id, sha)) = path.map_err(|e| invalid_path(&e))?;
    authorize(&backend, &headers, Role::Read, Some(&repo_id))?;
    validate_sha(&sha)?;
    let body = run_blocking(move || {
        let dir = git_checkout(&backend, &repo_id)?
            .ok_or_else(|| RestError::not_found(format!("repo `{repo_id}` has no Git checkout")))?;
        git_commit_diff(&dir, &sha)
    })
    .await?;
    Ok(ok_json(body))
}

fn ok_json(body: Value) -> Response {
    (StatusCode::OK, Json(body)).into_response()
}

fn invalid_path(rejection: &PathRejection) -> RestError {
    RestError::bad_request(format!("invalid path: {rejection}"))
}

fn invalid_query(rejection: &QueryRejection) -> RestError {
    RestError::bad_request(format!("invalid query: {rejection}"))
}

fn registry_error(error: &RegistryError) -> RestError {
    match error {
        RegistryError::NotFound(_) => RestError::not_found(error.to_string()),
        RegistryError::InvalidRepoId(_) => RestError::bad_request(error.to_string()),
        _ => RestError::internal(error.to_string()),
    }
}

async fn run_blocking<T, F>(call: F) -> Result<T, RestError>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, RestError> + Send + 'static,
{
    tokio::task::spawn_blocking(call)
        .await
        .map_err(|e| RestError::internal(format!("history task failed: {e}")))?
}

/// Whether the `/commits` query asks for the full-DAG view (any of [`DAG_VIEW_KEYS`]).
fn wants_dag_view(query: Option<&str>) -> bool {
    query.is_some_and(|query| {
        query.split('&').any(|pair| {
            let key = pair.split('=').next().unwrap_or_default();
            DAG_VIEW_KEYS.contains(&key)
        })
    })
}

/// `limit` defaulted to [`DEFAULT_LIMIT`] and clamped to `1..=MAX_LIMIT`.
fn clamp_limit(limit: Option<u64>) -> usize {
    limit
        .map_or(DEFAULT_LIMIT, |n| usize::try_from(n).unwrap_or(MAX_LIMIT))
        .clamp(1, MAX_LIMIT)
}

/// A numeric pagination offset (`None` / empty = 0).
fn parse_offset(cursor: Option<&str>) -> Result<usize, RestError> {
    match cursor.map(str::trim).filter(|c| !c.is_empty()) {
        None => Ok(0),
        Some(cursor) => cursor
            .parse::<usize>()
            .map_err(|_| RestError::bad_request("cursor must be a non-negative offset")),
    }
}

/// First row of the page: a numeric offset, or the row after the `commit_id` given as cursor.
fn page_start(cursor: Option<&str>, commits: &[DagCommit]) -> Result<usize, RestError> {
    let Some(cursor) = cursor.map(str::trim).filter(|c| !c.is_empty()) else {
        return Ok(0);
    };
    if cursor.len() <= 12 && cursor.bytes().all(|b| b.is_ascii_digit()) {
        return parse_offset(Some(cursor));
    }
    commits
        .iter()
        .position(|c| c.commit_id == cursor)
        .map(|at| at + 1)
        .ok_or_else(|| {
            RestError::bad_request(
                "unknown cursor: expected an offset or a commit_id of this history",
            )
        })
}

/// Refs ordered `main` first, then by name.
fn ordered_refs(refs: &BTreeMap<String, String>) -> Vec<(&str, &str)> {
    let mut ordered: Vec<(&str, &str)> = refs
        .iter()
        .map(|(name, tip)| (name.as_str(), tip.as_str()))
        .collect();
    ordered.sort_by_key(|&(name, _)| (name != MAIN_REF, name));
    ordered
}

/// Walk heads: one `branch` (404 when unknown) or every ref.
fn select_heads(
    refs: &BTreeMap<String, String>,
    branch: Option<&str>,
) -> Result<Vec<String>, RestError> {
    match branch {
        Some(branch) => refs
            .get(branch)
            .map(|tip| vec![tip.clone()])
            .ok_or_else(|| RestError::not_found(format!("branch `{branch}` not found"))),
        None => Ok(ordered_refs(refs)
            .into_iter()
            .map(|(_, tip)| tip.to_owned())
            .collect()),
    }
}

/// Load the history of `repo_id`: straight from the registry store when `backend` is the real
/// [`AppState`], through the `list_branches` / `log_commits` tools otherwise.
fn load_dag<B: RestBackend>(
    backend: &B,
    claims: &AgentClaims,
    repo_id: &str,
    branch: Option<&str>,
) -> Result<DagView, RestError> {
    let any: &dyn Any = backend;
    if let Some(state) = any.downcast_ref::<AppState>() {
        let handle = state
            .registry
            .open_or_get(repo_id)
            .map_err(|e| registry_error(&e))?;
        let store = handle.store();
        return build_view(store.list_refs(), branch, |id| {
            store.get_commit(id).ok().map(DagCommit::from)
        });
    }
    let listed = backend.call_tool(repo_id, claims, "list_branches", &json!({}))?;
    let refs: BTreeMap<String, String> = listed["branches"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|b| {
            Some((
                b["name"].as_str()?.to_owned(),
                b["commit_id"].as_str()?.to_owned(),
            ))
        })
        .collect();
    let mut known: BTreeMap<String, DagCommit> = BTreeMap::new();
    for head in select_heads(&refs, branch)? {
        if known.contains_key(&head) {
            continue;
        }
        let params = json!({ "ref": head, "limit": MAX_DAG_COMMITS });
        let log = backend.call_tool(repo_id, claims, "log_commits", &params)?;
        for commit in log["commits"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(DagCommit::from_summary)
        {
            known.entry(commit.commit_id.clone()).or_insert(commit);
        }
    }
    build_view(refs, branch, |id| known.get(id).cloned())
}

/// Walk, order and analyze the history reachable from `branch` (or every ref).
fn build_view<F>(
    refs: BTreeMap<String, String>,
    branch: Option<&str>,
    load: F,
) -> Result<DagView, RestError>
where
    F: FnMut(&str) -> Option<DagCommit>,
{
    let heads = select_heads(&refs, branch)?;
    let (commits, truncated) = walk_dag(&heads, MAX_DAG_COMMITS, load);
    let targets: Vec<String> = match branch {
        Some(branch) => vec![branch.to_owned()],
        None => refs.keys().cloned().collect(),
    };
    let analysis = analyze(&commits, &refs, &targets);
    Ok(DagView {
        commits,
        refs,
        analysis,
        truncated,
    })
}

/// Every commit reachable from `heads` through ALL parents (at most `max`), newest first by
/// `(seq, timestamp_ms, commit_id)`. Commits `load` cannot find are skipped.
fn walk_dag<F>(heads: &[String], max: usize, mut load: F) -> (Vec<DagCommit>, bool)
where
    F: FnMut(&str) -> Option<DagCommit>,
{
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut queue: VecDeque<String> = VecDeque::new();
    for head in heads {
        if seen.insert(head.clone()) {
            queue.push_back(head.clone());
        }
    }
    let mut commits = Vec::new();
    let mut truncated = false;
    while let Some(id) = queue.pop_front() {
        if commits.len() >= max {
            truncated = true;
            break;
        }
        let Some(commit) = load(&id) else {
            continue;
        };
        for parent in &commit.parents {
            if seen.insert(parent.clone()) {
                queue.push_back(parent.clone());
            }
        }
        commits.push(commit);
    }
    commits.sort_by(|a, b| b.sort_key().cmp(&a.sort_key()));
    (commits, truncated)
}

/// Label the walked DAG: refs per commit, branch hints (first-parent chains claimed by `main`
/// first, then by the other refs, then by the source branch of each merge), merge sources and
/// the merged branches.
fn analyze(
    commits: &[DagCommit],
    refs: &BTreeMap<String, String>,
    targets: &[String],
) -> DagAnalysis {
    let index: BTreeMap<&str, usize> = commits
        .iter()
        .enumerate()
        .map(|(at, c)| (c.commit_id.as_str(), at))
        .collect();
    let order = ordered_refs(refs);
    let mut analysis = DagAnalysis::default();
    for &(name, tip) in &order {
        if index.contains_key(tip) {
            analysis
                .refs_at
                .entry(tip.to_owned())
                .or_default()
                .push(name.to_owned());
        }
    }
    for &(name, tip) in &order {
        claim_first_parent_chain(commits, &index, tip, name, &mut analysis.branch_hint);
    }
    for merge in commits.iter().filter(|c| c.is_merge()) {
        if let Some(source) = merge_source_hint(merge, &analysis.refs_at, &analysis.branch_hint) {
            analysis
                .merge_source
                .insert(merge.commit_id.clone(), source);
        }
    }
    // Newest merges first: a side branch is claimed before the merges nested inside it.
    for merge in commits.iter().filter(|c| c.is_merge()) {
        for (k, side) in merge.parents.iter().enumerate().skip(1) {
            let name = if k == 1 {
                analysis.merge_source.get(&merge.commit_id).cloned()
            } else {
                side_name(side, &analysis.refs_at, &analysis.branch_hint)
            };
            if let Some(name) = name {
                claim_first_parent_chain(commits, &index, side, &name, &mut analysis.branch_hint);
            }
        }
    }
    analysis.merged_branches = detect_merged_branches(commits, &index, &order, targets, &analysis);
    analysis
}

/// Give `name` to every not-yet-claimed commit on the first-parent chain from `tip`.
fn claim_first_parent_chain(
    commits: &[DagCommit],
    index: &BTreeMap<&str, usize>,
    tip: &str,
    name: &str,
    hints: &mut BTreeMap<String, String>,
) {
    let mut cursor = index.get(tip).copied();
    while let Some(at) = cursor {
        let commit = &commits[at];
        match hints.entry(commit.commit_id.clone()) {
            Entry::Occupied(_) => break,
            Entry::Vacant(slot) => {
                slot.insert(name.to_owned());
            }
        }
        cursor = commit
            .parents
            .first()
            .and_then(|parent| index.get(parent.as_str()).copied());
    }
}

/// The branch a merge commit merged in: its message (`merge <src> into <dst>`, Git's
/// `Merge branch '<src>'`, ...), else a ref on its second parent, else that parent's hint.
fn merge_source_hint(
    merge: &DagCommit,
    refs_at: &BTreeMap<String, Vec<String>>,
    hints: &BTreeMap<String, String>,
) -> Option<String> {
    if let Some((source, _)) = merge.message.as_deref().and_then(parse_merge_message) {
        return Some(source);
    }
    let side = merge.parents.get(1)?;
    let own = hints.get(&merge.commit_id);
    refs_at
        .get(side)
        .and_then(|names| names.iter().find(|name| Some(*name) != own))
        .or_else(|| hints.get(side).filter(|name| Some(*name) != own))
        .cloned()
}

/// A ref at `side`, else its branch hint.
fn side_name(
    side: &str,
    refs_at: &BTreeMap<String, Vec<String>>,
    hints: &BTreeMap<String, String>,
) -> Option<String> {
    refs_at
        .get(side)
        .and_then(|names| names.first())
        .or_else(|| hints.get(side))
        .cloned()
}

/// Every commit reachable from `tip` (inclusive) within the walked DAG.
fn ancestors_of<'a>(
    commits: &'a [DagCommit],
    index: &BTreeMap<&str, usize>,
    tip: &str,
) -> BTreeSet<&'a str> {
    let mut seen: BTreeSet<&'a str> = BTreeSet::new();
    let mut stack: Vec<usize> = index.get(tip).copied().into_iter().collect();
    while let Some(at) = stack.pop() {
        let commit = &commits[at];
        if seen.insert(commit.commit_id.as_str()) {
            stack.extend(
                commit
                    .parents
                    .iter()
                    .filter_map(|parent| index.get(parent.as_str()).copied()),
            );
        }
    }
    seen
}

/// Branches merged into other branches: every side parent of a merge commit (cross-branch
/// merges included), plus every live ref whose tip is an ancestor of another ref (`main` is
/// checked first), deduplicated by `(merge_commit_id, source_tip)`. Newest first.
fn detect_merged_branches(
    commits: &[DagCommit],
    index: &BTreeMap<&str, usize>,
    order: &[(&str, &str)],
    targets: &[String],
    analysis: &DagAnalysis,
) -> Vec<MergedBranch> {
    let mut merged: Vec<MergedBranch> = Vec::new();
    for merge in commits.iter().filter(|c| c.is_merge()) {
        let target = merge
            .message
            .as_deref()
            .and_then(parse_merge_message)
            .and_then(|(_, target)| target)
            .or_else(|| analysis.branch_hint.get(&merge.commit_id).cloned())
            .or_else(|| {
                analysis
                    .refs_at
                    .get(&merge.commit_id)
                    .and_then(|names| names.first().cloned())
            });
        for (k, side) in merge.parents.iter().enumerate().skip(1) {
            let named = if k == 1 {
                analysis.merge_source.get(&merge.commit_id).cloned()
            } else {
                None
            };
            let name = named
                .or_else(|| side_name(side, &analysis.refs_at, &analysis.branch_hint))
                .unwrap_or_else(|| short_id(side).to_owned());
            merged.push(MergedBranch {
                name,
                merge_commit_id: Some(merge.commit_id.clone()),
                target_branch: target.clone(),
                source_tip: side.clone(),
                timestamp_ms: merge.timestamp_ms,
                via: "merge_commit",
            });
        }
    }
    let mut recorded: BTreeSet<&str> = BTreeSet::new();
    for &(target, target_tip) in order
        .iter()
        .filter(|(name, _)| targets.iter().any(|t| t == name))
        .take(MAX_ANCESTRY_TARGETS)
    {
        let ancestors = ancestors_of(commits, index, target_tip);
        for &(name, tip) in order {
            if name == target
                || tip == target_tip
                || recorded.contains(name)
                || !ancestors.contains(tip)
            {
                continue;
            }
            recorded.insert(name);
            let merge = commits.iter().find(|c| {
                ancestors.contains(c.commit_id.as_str())
                    && c.parents.iter().skip(1).any(|p| p == tip)
            });
            let existing = merge.and_then(|m| {
                merged.iter_mut().find(|b| {
                    b.merge_commit_id.as_deref() == Some(m.commit_id.as_str())
                        && b.source_tip == tip
                })
            });
            if let Some(existing) = existing {
                // The live ref name is authoritative over message / hint guesses.
                name.clone_into(&mut existing.name);
                if existing.target_branch.is_none() {
                    existing.target_branch = Some(target.to_owned());
                }
            } else {
                let timestamp_ms = merge.map_or_else(
                    || index.get(tip).and_then(|&at| commits[at].timestamp_ms),
                    |m| m.timestamp_ms,
                );
                merged.push(MergedBranch {
                    name: name.to_owned(),
                    merge_commit_id: merge.map(|m| m.commit_id.clone()),
                    target_branch: Some(target.to_owned()),
                    source_tip: tip.to_owned(),
                    timestamp_ms,
                    via: if merge.is_some() {
                        "merge_commit"
                    } else {
                        "fast_forward"
                    },
                });
            }
        }
    }
    merged.sort_by(|a, b| {
        b.timestamp_ms
            .cmp(&a.timestamp_ms)
            .then_with(|| a.name.cmp(&b.name))
    });
    merged
}

/// `(source, target)` of a merge commit message: `merge <src> into <dst>`,
/// `Merge branch '<src>' [into <dst>]`, `Merge remote-tracking branch '<src>' into <dst>` or
/// `Merge pull request #N from <src>`. Free text such as `merge conflicts fixed` is `None`.
pub(crate) fn parse_merge_message(message: &str) -> Option<(String, Option<String>)> {
    let line = message.lines().next()?.trim();
    let (verb, rest) = line.split_once(char::is_whitespace)?;
    if !verb.eq_ignore_ascii_case("merge") {
        return None;
    }
    let mut rest = rest.trim();
    let mut explicit = false;
    for prefix in ["remote-tracking branch ", "branch ", "branches "] {
        if let Some(stripped) = strip_prefix_ci(rest, prefix) {
            rest = stripped.trim_start();
            explicit = true;
            break;
        }
    }
    if let Some(stripped) = strip_prefix_ci(rest, "pull request ") {
        let (_, from) = split_once_ci(stripped, " from ")?;
        return Some((branch_token(from)?, None));
    }
    match split_once_ci(rest, " into ") {
        Some((source, target)) => Some((branch_token(source)?, branch_token(target))),
        None if explicit => Some((branch_token(rest)?, None)),
        None => None,
    }
}

fn strip_prefix_ci<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    let head = text.get(..prefix.len())?;
    if head.eq_ignore_ascii_case(prefix) {
        text.get(prefix.len()..)
    } else {
        None
    }
}

fn split_once_ci<'a>(text: &'a str, needle: &str) -> Option<(&'a str, &'a str)> {
    let at = text.to_ascii_lowercase().find(needle)?;
    Some((text.get(..at)?, text.get(at + needle.len()..)?))
}

/// First word of `text` with quotes / punctuation trimmed, if it looks like a branch name.
fn branch_token(text: &str) -> Option<String> {
    let token = text
        .split_whitespace()
        .next()?
        .trim_matches(|c: char| matches!(c, '\'' | '"' | '`' | ',' | ':' | ';' | '.' | '(' | ')'));
    let plausible = !token.is_empty()
        && token.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.' | b'+' | b'@')
        });
    plausible.then(|| token.to_owned())
}

fn short_id(id: &str) -> &str {
    id.get(..12).unwrap_or(id)
}

fn commit_row(commit: &DagCommit, analysis: &DagAnalysis) -> Value {
    let id = &commit.commit_id;
    json!({
        "commit_id": id,
        "seq": commit.seq,
        "parents": commit.parents,
        "is_merge": commit.is_merge(),
        "agent_id": commit.agent_id,
        "timestamp_ms": commit.timestamp_ms,
        "message": commit.message,
        "written_symbols": commit.written_symbols,
        "refs": analysis.refs_at.get(id).cloned().unwrap_or_default(),
        "branch_hint": analysis.branch_hint.get(id),
        "merge_source_hint": analysis.merge_source.get(id),
    })
}

/// One page of the DAG view (the shared v4 JSON contract).
fn history_page(
    repo_id: &str,
    view: &DagView,
    start: usize,
    limit: usize,
    include_merged: bool,
) -> Value {
    let total = view.commits.len();
    let start = start.min(total);
    let end = start.saturating_add(limit).min(total);
    let has_more = end < total;
    let commits: Vec<Value> = view
        .commits
        .get(start..end)
        .unwrap_or_default()
        .iter()
        .map(|c| commit_row(c, &view.analysis))
        .collect();
    let merged_branches: Vec<Value> = if include_merged {
        view.analysis
            .merged_branches
            .iter()
            .map(MergedBranch::to_json)
            .collect()
    } else {
        Vec::new()
    };
    let refs: Vec<Value> = ordered_refs(&view.refs)
        .into_iter()
        .map(|(name, commit_id)| json!({ "name": name, "commit_id": commit_id }))
        .collect();
    json!({
        "ok": true,
        "repo_id": repo_id,
        "total_commits": total,
        "next_cursor": has_more.then(|| end.to_string()),
        "has_more": has_more,
        "commits": commits,
        "merged_branches": merged_branches,
        "refs": refs,
        "truncated": view.truncated,
    })
}

/// A Git revision safe to pass as an argv element: 1..=256 bytes of `[A-Za-z0-9/._~^@+{}-]`,
/// not starting with `-` (no flag injection), without `..` (no ranges) or control bytes.
pub(crate) fn validate_git_ref(git_ref: &str) -> Result<(), RestError> {
    let reason = if git_ref.is_empty() || git_ref.len() > MAX_GIT_REF_LEN {
        Some("must be 1..=256 bytes")
    } else if git_ref.starts_with('-') {
        Some("must not start with `-`")
    } else if git_ref.contains("..") {
        Some("must not contain `..`")
    } else if git_ref.bytes().any(|b| b.is_ascii_control()) {
        Some("must not contain control characters")
    } else if !git_ref.bytes().all(|b| {
        b.is_ascii_alphanumeric()
            || matches!(
                b,
                b'/' | b'.' | b'_' | b'-' | b'~' | b'^' | b'@' | b'+' | b'{' | b'}'
            )
    }) {
        Some("may only contain [A-Za-z0-9/._~^@+{}-]")
    } else {
        None
    };
    match reason {
        None => Ok(()),
        Some(reason) => Err(RestError::bad_request(format!("invalid git_ref: {reason}"))),
    }
}

/// A Git object name: 7..=40 ASCII hex digits.
pub(crate) fn validate_sha(sha: &str) -> Result<(), RestError> {
    if (7..=40).contains(&sha.len()) && sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        Ok(())
    } else {
        Err(RestError::bad_request(
            "sha must be 7..=40 hexadecimal characters",
        ))
    }
}

fn short_sha(sha: &str) -> &str {
    sha.get(..7).unwrap_or(sha)
}

/// The host Git checkout of `repo_id` (`repo_root` holding a `.git`), `None` without one.
fn git_checkout<B: RestBackend>(backend: &B, repo_id: &str) -> Result<Option<PathBuf>, RestError> {
    let repo = backend
        .list_repos()
        .into_iter()
        .find(|repo| repo.repo_id == repo_id)
        .ok_or_else(|| RestError::not_found(format!("repo `{repo_id}` is not registered")))?;
    Ok(repo
        .repo_root
        .map(PathBuf::from)
        .filter(|root| root.join(".git").exists()))
}

fn no_git_body(repo_id: &str, git_ref: &str) -> Value {
    json!({
        "ok": true,
        "repo_id": repo_id,
        "has_git": false,
        "git_ref": git_ref,
        "total_commits": 0,
        "next_cursor": Value::Null,
        "has_more": false,
        "branches": [],
        "commits": [],
    })
}

/// One page of `git log <git_ref>` plus the branch heads.
fn git_log_page(
    dir: &FsPath,
    repo_id: &str,
    git_ref: &str,
    offset: usize,
    limit: usize,
) -> Result<Value, RestError> {
    let count = run_git(
        dir,
        &["rev-list", "--count", "--end-of-options", git_ref, "--"],
        64,
    );
    let total = match count {
        Ok(out) => String::from_utf8_lossy(&out.stdout)
            .trim()
            .parse::<usize>()
            .map_err(|e| RestError::internal(format!("unexpected `git rev-list` output: {e}")))?,
        // An unborn HEAD is an empty repository, not an error.
        Err(GitError::Failed(_)) if git_ref == "HEAD" => 0,
        Err(GitError::Failed(message)) => {
            return Err(RestError::not_found(format!(
                "git ref `{git_ref}` not found: {message}"
            )));
        }
        Err(other) => return Err(git_error(other)),
    };
    let commits = if offset >= total {
        Vec::new()
    } else {
        let skip = format!("--skip={offset}");
        let max_count = format!("--max-count={limit}");
        let out = run_git(
            dir,
            &[
                "log",
                "--no-color",
                "--no-show-signature",
                &skip,
                &max_count,
                GIT_LOG_FORMAT,
                "--end-of-options",
                git_ref,
                "--",
            ],
            MAX_GIT_LIST_BYTES,
        )
        .map_err(git_error)?;
        parse_git_log(&String::from_utf8_lossy(&out.stdout))
    };
    let end = offset.saturating_add(commits.len());
    let has_more = end < total;
    Ok(json!({
        "ok": true,
        "repo_id": repo_id,
        "has_git": true,
        "git_ref": git_ref,
        "total_commits": total,
        "next_cursor": has_more.then(|| end.to_string()),
        "has_more": has_more,
        "branches": git_branches(dir),
        "commits": commits,
    }))
}

/// Parse [`GIT_LOG_FORMAT`] records (one per line).
fn parse_git_log(text: &str) -> Vec<Value> {
    text.lines()
        .filter_map(|line| {
            let mut fields = line.split('\x1f');
            let sha = fields.next()?.trim();
            if sha.is_empty() {
                return None;
            }
            let parents: Vec<&str> = fields.next()?.split_whitespace().collect();
            let author = fields.next()?;
            let seconds = fields.next()?.trim().parse::<u64>().unwrap_or_default();
            let subject = fields.next()?;
            let refs: Vec<&str> = fields
                .next()
                .unwrap_or_default()
                .split(", ")
                .map(str::trim)
                .filter(|r| !r.is_empty())
                .collect();
            Some(json!({
                "sha": sha,
                "short_sha": short_sha(sha),
                "is_merge": parents.len() > 1,
                "parents": parents,
                "author": author,
                "timestamp_ms": seconds.saturating_mul(1000),
                "subject": subject,
                "refs": refs,
            }))
        })
        .collect()
}

/// Local and `origin` branch heads, most recently committed first (symbolic refs skipped).
fn git_branches(dir: &FsPath) -> Vec<Value> {
    let Ok(out) = run_git(
        dir,
        &[
            "for-each-ref",
            "--sort=-committerdate",
            "--format=%(refname:short)%1f%(objectname)%1f%(symref)",
            "refs/heads",
            "refs/remotes/origin",
        ],
        MAX_GIT_LIST_BYTES,
    ) else {
        return Vec::new();
    };
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|line| {
            let mut fields = line.split('\x1f');
            let name = fields.next()?.trim();
            let sha = fields.next()?.trim();
            let symref = fields.next().unwrap_or_default().trim();
            (!name.is_empty() && symref.is_empty()).then(|| json!({ "name": name, "sha": sha }))
        })
        .take(MAX_GIT_BRANCHES)
        .collect()
}

/// `git show` of one commit (first-parent diff for merges), parsed for the Diff Inspector.
fn git_commit_diff(dir: &FsPath, sha: &str) -> Result<Value, RestError> {
    let revision = format!("{sha}^{{commit}}");
    let out = run_git(
        dir,
        &[
            "show",
            "--no-color",
            "--no-ext-diff",
            "--no-textconv",
            "--no-show-signature",
            "--unified=3",
            "--find-renames",
            "--diff-merges=first-parent",
            "--patch",
            GIT_SHOW_FORMAT,
            "--end-of-options",
            &revision,
            "--",
        ],
        MAX_DIFF_BYTES,
    )
    .map_err(|error| match error {
        GitError::Failed(message) => {
            RestError::not_found(format!("git commit `{sha}` not found: {message}"))
        }
        other => git_error(other),
    })?;
    parse_git_show(&String::from_utf8_lossy(&out.stdout), out.truncated)
        .ok_or_else(|| RestError::internal("unexpected `git show` output"))
}

/// Parse [`GIT_SHOW_FORMAT`] header + unified patch.
fn parse_git_show(text: &str, truncated: bool) -> Option<Value> {
    let (header, patch) = text.split_once('\x1e')?;
    let mut fields = header.splitn(6, '\x1f');
    let sha = fields.next()?.trim();
    let parents: Vec<&str> = fields.next()?.split_whitespace().collect();
    let author = fields.next()?;
    let seconds = fields.next()?.trim().parse::<u64>().unwrap_or_default();
    let subject = fields.next()?;
    let body = fields.next().unwrap_or_default().trim();
    let files: Vec<Value> = parse_patch(patch).iter().map(FileDiff::to_json).collect();
    Some(json!({
        "ok": true,
        "source": "git",
        "sha": sha,
        "short_sha": short_sha(sha),
        "is_merge": parents.len() > 1,
        "parents": parents,
        "author": author,
        "timestamp_ms": seconds.saturating_mul(1000),
        "subject": subject,
        "body": body,
        "truncated": truncated,
        "files": files,
    }))
}

/// One file of a parsed unified patch.
#[derive(Debug)]
struct FileDiff {
    path: String,
    old_path: Option<String>,
    status: &'static str,
    additions: usize,
    deletions: usize,
    binary: bool,
    lines: Vec<Value>,
}

impl FileDiff {
    /// From the `a/<old> b/<new>` tail of a `diff --git` line.
    fn from_git_header(rest: &str) -> Self {
        let (old, new) = split_git_header(rest.trim_end());
        Self {
            old_path: (old != new).then_some(old),
            path: new,
            status: "modified",
            additions: 0,
            deletions: 0,
            binary: false,
            lines: Vec::new(),
        }
    }

    fn push_line(&mut self, kind: &str, text: &str) {
        self.lines
            .push(json!({ "kind": kind, "text": text, "highlights": [] }));
    }

    fn push_hunk_line(&mut self, line: &str) {
        if let Some(text) = line.strip_prefix('+') {
            self.additions += 1;
            self.push_line("add", text);
        } else if let Some(text) = line.strip_prefix('-') {
            self.deletions += 1;
            self.push_line("del", text);
        } else if !line.starts_with('\\') {
            self.push_line("ctx", line.strip_prefix(' ').unwrap_or(line));
        }
    }

    fn apply_extended_header(&mut self, line: &str) {
        if let Some(path) = line.strip_prefix("rename from ") {
            self.old_path = Some(unquote(path));
            self.status = "renamed";
        } else if let Some(path) = line.strip_prefix("rename to ") {
            self.path = unquote(path);
        } else if let Some(path) = line.strip_prefix("copy from ") {
            self.old_path = Some(unquote(path));
            self.status = "added";
        } else if let Some(path) = line.strip_prefix("copy to ") {
            self.path = unquote(path);
        } else if line.starts_with("new file mode") {
            self.status = "added";
        } else if line.starts_with("deleted file mode") {
            self.status = "deleted";
        } else if line.starts_with("Binary files ") || line.starts_with("GIT binary patch") {
            self.binary = true;
        } else if let Some(path) = line.strip_prefix("+++ ") {
            let path = unquote(path);
            if path != "/dev/null" {
                self.path = strip_side(&path, "b/");
            }
        }
    }

    fn to_json(&self) -> Value {
        let old_path = if self.status == "renamed" || self.status == "added" {
            self.old_path.clone()
        } else {
            None
        };
        json!({
            "path": self.path,
            "old_path": old_path,
            "status": self.status,
            "additions": self.additions,
            "deletions": self.deletions,
            "binary": self.binary,
            "diff_lines": self.lines,
        })
    }
}

/// Split a unified patch into files: hunk headers become `gap` rows, `+` / `-` / ` ` lines
/// `add` / `del` / `ctx` rows.
fn parse_patch(patch: &str) -> Vec<FileDiff> {
    let mut files: Vec<FileDiff> = Vec::new();
    let mut in_hunk = false;
    for line in patch.lines() {
        if let Some(header) = line.strip_prefix("diff --git ") {
            files.push(FileDiff::from_git_header(header));
            in_hunk = false;
        } else if let Some(file) = files.last_mut() {
            if line.starts_with("@@") {
                in_hunk = true;
                file.push_line("gap", line);
            } else if in_hunk {
                file.push_hunk_line(line);
            } else {
                file.apply_extended_header(line);
            }
        }
    }
    files
}

/// `(old, new)` paths of `a/<old> b/<new>` (either side possibly C-quoted).
fn split_git_header(rest: &str) -> (String, String) {
    for separator in [" \"b/", " b/"] {
        if let Some(at) = rest.rfind(separator) {
            let old = unquote(rest.get(..at).unwrap_or_default());
            let new = unquote(rest.get(at + 1..).unwrap_or_default());
            return (strip_side(&old, "a/"), strip_side(&new, "b/"));
        }
    }
    let path = strip_side(&unquote(rest), "a/");
    (path.clone(), path)
}

fn strip_side(path: &str, side: &str) -> String {
    path.strip_prefix(side).unwrap_or(path).to_owned()
}

/// Undo Git's C-style path quoting (`"a/sp\"ace"`); unquoted paths pass through.
fn unquote(text: &str) -> String {
    let text = text.trim_end_matches('\t');
    let Some(inner) = text.strip_prefix('"').and_then(|t| t.strip_suffix('"')) else {
        return text.to_owned();
    };
    let mut out = String::with_capacity(inner.len());
    let mut escaped = false;
    for c in inner.chars() {
        if escaped {
            out.push(match c {
                'n' => '\n',
                't' => '\t',
                other => other,
            });
            escaped = false;
        } else if c == '\\' {
            escaped = true;
        } else {
            out.push(c);
        }
    }
    out
}

/// Captured output of [`run_git`].
#[derive(Debug)]
struct GitOutput {
    stdout: Vec<u8>,
    /// `stdout` hit the byte cap (Git was cut off).
    truncated: bool,
}

#[derive(Debug)]
enum GitError {
    /// Git could not be started or waited for.
    Spawn(String),
    /// Git exited non-zero (carries its trimmed `stderr`).
    Failed(String),
    TimedOut,
}

fn git_error(error: GitError) -> RestError {
    match error {
        GitError::Spawn(message) => RestError::unavailable(message),
        GitError::Failed(message) => RestError::internal(format!("git failed: {message}")),
        GitError::TimedOut => RestError::unavailable("git timed out"),
    }
}

/// Run `git -C dir args...` read-only: no shell, no prompts, no optional locks, no inherited
/// `GIT_DIR` / `GIT_WORK_TREE`, [`GIT_TIMEOUT`], `stdout` capped at `cap` bytes (reading stops
/// there and Git is cut off by the closed pipe).
fn run_git(dir: &FsPath, args: &[&str], cap: usize) -> Result<GitOutput, GitError> {
    let mut child = sace_host::command("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "core.quotepath=off", "-c", "color.ui=never"])
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| GitError::Spawn(format!("cannot run git: {e}")))?;
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let stdout_reader = std::thread::spawn(move || read_capped(stdout, cap));
    let stderr_reader = std::thread::spawn(move || read_capped(stderr, MAX_STDERR_BYTES));
    let status = wait_with_timeout(&mut child);
    let (stdout, truncated) = stdout_reader.join().unwrap_or_default();
    let (stderr, _) = stderr_reader.join().unwrap_or_default();
    let status = status?;
    if truncated || status.success() {
        Ok(GitOutput { stdout, truncated })
    } else {
        Err(GitError::Failed(
            String::from_utf8_lossy(&stderr).trim().to_owned(),
        ))
    }
}

/// Read at most `cap` bytes (`true` when more were available).
fn read_capped<R: Read>(reader: Option<R>, cap: usize) -> (Vec<u8>, bool) {
    let mut buf = Vec::new();
    if let Some(reader) = reader {
        let limit = u64::try_from(cap).unwrap_or(u64::MAX).saturating_add(1);
        // A read error keeps the partial output; the exit status reports the failure.
        let _ = reader.take(limit).read_to_end(&mut buf);
    }
    let truncated = buf.len() > cap;
    buf.truncate(cap);
    (buf, truncated)
}

/// Poll `child` until it exits or [`GIT_TIMEOUT`] elapses (then kill it). No clock reads.
fn wait_with_timeout(child: &mut Child) -> Result<ExitStatus, GitError> {
    const TICK: Duration = Duration::from_millis(10);
    let ticks = GIT_TIMEOUT.as_millis() / TICK.as_millis();
    for _ in 0..ticks {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status),
            Ok(None) => std::thread::sleep(TICK),
            Err(e) => return Err(GitError::Spawn(format!("cannot wait for git: {e}"))),
        }
    }
    let _ = child.kill();
    let _ = child.wait();
    Err(GitError::TimedOut)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dc(id: &str, parents: &[&str], seq: u64, message: &str) -> DagCommit {
        DagCommit {
            commit_id: id.to_owned(),
            parents: parents.iter().map(|p| (*p).to_owned()).collect(),
            seq,
            agent_id: "ubuntu-swarm".to_owned(),
            timestamp_ms: Some(1_796_182_000_000 + seq),
            message: (!message.is_empty()).then(|| message.to_owned()),
            written_symbols: 3,
        }
    }

    fn view(
        commits: Vec<DagCommit>,
        refs: &[(&str, &str)],
        branch: Option<&str>,
    ) -> Result<DagView, RestError> {
        let known: BTreeMap<String, DagCommit> = commits
            .into_iter()
            .map(|c| (c.commit_id.clone(), c))
            .collect();
        let refs = refs
            .iter()
            .map(|(name, tip)| ((*name).to_owned(), (*tip).to_owned()))
            .collect();
        build_view(refs, branch, |id| known.get(id).cloned())
    }

    fn page(view: &DagView, cursor: Option<&str>, limit: usize) -> Value {
        let start = page_start(cursor, &view.commits).unwrap();
        history_page("sace", view, start, limit, true)
    }

    fn ids(page: &Value) -> Vec<String> {
        page["commits"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["commit_id"].as_str().unwrap().to_owned())
            .collect()
    }

    fn row<'a>(page: &'a Value, id: &str) -> &'a Value {
        page["commits"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["commit_id"] == json!(id))
            .unwrap_or_else(|| panic!("commit {id} missing from {page}"))
    }

    fn merged<'a>(page: &'a Value, name: &str) -> Vec<&'a Value> {
        page["merged_branches"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|b| b["name"] == json!(name))
            .collect()
    }

    /// 60 commits on `main` plus a 10-commit `feat/x` forked at `m30`.
    fn long_history() -> DagView {
        let mut commits = Vec::new();
        for i in 0..60u64 {
            let parent = format!("m{:02}", i.saturating_sub(1));
            let parents: Vec<&str> = if i == 0 {
                Vec::new()
            } else {
                vec![parent.as_str()]
            };
            commits.push(dc(&format!("m{i:02}"), &parents, i, ""));
        }
        for j in 0..10u64 {
            let parent = if j == 0 {
                "m30".to_owned()
            } else {
                format!("f{}", j - 1)
            };
            commits.push(dc(&format!("f{j}"), &[parent.as_str()], 100 + j, ""));
        }
        view(commits, &[("main", "m59"), ("feat/x", "f9")], None).unwrap()
    }

    #[test]
    fn dag_pagination_walks_every_ref_far_beyond_25_commits() {
        let history = long_history();
        let first = page(&history, None, 25);
        assert_eq!(first["total_commits"], json!(70));
        assert_eq!(first["has_more"], json!(true));
        assert_eq!(first["next_cursor"], json!("25"));
        let first_ids = ids(&first);
        assert_eq!(first_ids.len(), 25);
        // Newest first by seq: the feature branch (seq 100+) precedes main.
        assert_eq!(first_ids[0], "f9");
        assert_eq!(first_ids[10], "m59");

        let second = page(&history, Some("25"), 25);
        let by_commit = page(&history, first_ids.last().map(String::as_str), 25);
        assert_eq!(ids(&second), ids(&by_commit), "commit_id cursor == offset");
        assert_eq!(ids(&second)[0], "m44");

        let last = page(&history, Some("50"), 25);
        assert_eq!(ids(&last).len(), 20);
        assert_eq!(last["has_more"], json!(false));
        assert_eq!(last["next_cursor"], Value::Null);
        assert_eq!(ids(&last).last().map(String::as_str), Some("m00"));

        // Every commit exactly once across the pages.
        let mut all: Vec<String> = Vec::new();
        for cursor in ["0", "25", "50"] {
            all.extend(ids(&page(&history, Some(cursor), 25)));
        }
        let unique: BTreeSet<&String> = all.iter().collect();
        assert_eq!((all.len(), unique.len()), (70, 70));

        assert_eq!(row(&first, "f0")["branch_hint"], json!("feat/x"));
        assert_eq!(row(&second, "m30")["branch_hint"], json!("main"));
        assert_eq!(row(&first, "m59")["refs"], json!(["main"]));
        assert_eq!(first["refs"][0]["name"], json!("main"));
        assert_eq!(first["merged_branches"], json!([]));

        let err = page_start(Some("not-a-commit"), &history.commits).unwrap_err();
        assert_eq!(err.status, StatusCode::BAD_REQUEST);
        assert_eq!(page(&history, Some("9999"), 25)["commits"], json!([]));
    }

    #[test]
    fn limits_are_defaulted_and_clamped() {
        assert_eq!(clamp_limit(None), 100);
        assert_eq!(clamp_limit(Some(0)), 1);
        assert_eq!(clamp_limit(Some(250)), 250);
        assert_eq!(clamp_limit(Some(10_000)), 500);
        assert_eq!(parse_offset(None).unwrap(), 0);
        assert_eq!(parse_offset(Some("40")).unwrap(), 40);
        assert!(parse_offset(Some("-1")).is_err());
    }

    #[test]
    fn dag_view_is_selected_only_by_v4_keys() {
        assert!(!wants_dag_view(None));
        assert!(!wants_dag_view(Some("limit=5")));
        assert!(!wants_dag_view(Some("limit=5&ref=dev")));
        assert!(wants_dag_view(Some("limit=100&include_merged=true")));
        assert!(wants_dag_view(Some("cursor=0")));
        assert!(wants_dag_view(Some("branch=main&limit=10")));
    }

    #[test]
    fn two_parent_merge_is_detected_with_its_source_branch() {
        let commits = vec![
            dc("m0", &[], 1, "init"),
            dc("f0", &["m0"], 2, "deps: add"),
            dc("m1", &["m0"], 3, "main work"),
            dc("f1", &["f0"], 4, "deps: more"),
            dc("M", &["m1", "f1"], 5, "merge feat/deps into main"),
        ];
        // The feature ref is gone: only the merge commit remembers it.
        let history = view(commits, &[("main", "M")], None).unwrap();
        let body = page(&history, None, 100);
        let merge = row(&body, "M");
        assert_eq!(merge["is_merge"], json!(true));
        assert_eq!(merge["parents"], json!(["m1", "f1"]));
        assert_eq!(merge["merge_source_hint"], json!("feat/deps"));
        assert_eq!(merge["branch_hint"], json!("main"));
        assert_eq!(merge["refs"], json!(["main"]));
        assert_eq!(row(&body, "f1")["branch_hint"], json!("feat/deps"));
        assert_eq!(row(&body, "f0")["branch_hint"], json!("feat/deps"));
        assert_eq!(row(&body, "m1")["is_merge"], json!(false));
        assert_eq!(row(&body, "m1")["merge_source_hint"], Value::Null);

        let deps = merged(&body, "feat/deps");
        assert_eq!(deps.len(), 1, "{body}");
        assert_eq!(deps[0]["merge_commit_id"], json!("M"));
        assert_eq!(deps[0]["target_branch"], json!("main"));
        assert_eq!(deps[0]["source_tip"], json!("f1"));
        assert_eq!(body["merged_branches"].as_array().unwrap().len(), 1);

        let without = history_page("sace", &history, 0, 100, false);
        assert_eq!(without["merged_branches"], json!([]));
    }

    #[test]
    fn cross_branch_merges_and_ref_ancestry_are_reported_once() {
        let commits = || {
            vec![
                dc("m0", &[], 1, "init"),
                dc("b1", &["m0"], 2, "b work"),
                dc("a1", &["m0"], 3, "a work"),
                dc("A2", &["a1", "b1"], 4, "merge feat/b into feat/a"),
                dc("m1", &["m0"], 5, "main work"),
                dc("M", &["m1", "A2"], 6, "sync from swarm"),
            ]
        };
        let refs = [
            ("main", "M"),
            ("feat/a", "A2"),
            ("feat/b", "b1"),
            ("feat/fresh", "m1"),
        ];
        let history = view(commits(), &refs, None).unwrap();
        let body = page(&history, None, 100);
        assert_eq!(body["total_commits"], json!(6));
        // No message hint on M: the live ref on its second parent names the source.
        assert_eq!(row(&body, "M")["merge_source_hint"], json!("feat/a"));
        assert_eq!(row(&body, "A2")["merge_source_hint"], json!("feat/b"));
        assert_eq!(row(&body, "a1")["branch_hint"], json!("feat/a"));
        assert_eq!(row(&body, "b1")["branch_hint"], json!("feat/b"));

        let into_main = merged(&body, "feat/a");
        assert_eq!(into_main.len(), 1, "{body}");
        assert_eq!(into_main[0]["merge_commit_id"], json!("M"));
        assert_eq!(into_main[0]["target_branch"], json!("main"));
        assert_eq!(into_main[0]["source_tip"], json!("A2"));

        let cross = merged(&body, "feat/b");
        assert_eq!(cross.len(), 1, "deduplicated: {body}");
        assert_eq!(cross[0]["merge_commit_id"], json!("A2"));
        assert_eq!(cross[0]["target_branch"], json!("feat/a"));
        assert_eq!(cross[0]["source_tip"], json!("b1"));

        let fast_forward = merged(&body, "feat/fresh");
        assert_eq!(fast_forward.len(), 1, "{body}");
        assert_eq!(fast_forward[0]["merge_commit_id"], Value::Null);
        assert_eq!(fast_forward[0]["target_branch"], json!("main"));
        assert_eq!(fast_forward[0]["via"], json!("fast_forward"));
        assert_eq!(body["merged_branches"].as_array().unwrap().len(), 3);
        // Newest first.
        assert_eq!(body["merged_branches"][0]["name"], json!("feat/a"));

        let only_a = view(commits(), &refs, Some("feat/a")).unwrap();
        let body = page(&only_a, None, 100);
        assert_eq!(ids(&body), ["A2", "a1", "b1", "m0"]);
        assert_eq!(body["merged_branches"].as_array().unwrap().len(), 1);
        assert_eq!(merged(&body, "feat/b")[0]["target_branch"], json!("feat/a"));

        let err = view(commits(), &refs, Some("nope")).unwrap_err();
        assert_eq!(err.status, StatusCode::NOT_FOUND);
    }

    #[test]
    fn walk_is_capped_and_skips_missing_parents() {
        let commits = vec![dc("c2", &["c1"], 2, ""), dc("c1", &["gone"], 1, "")];
        let known: BTreeMap<String, DagCommit> = commits
            .into_iter()
            .map(|c| (c.commit_id.clone(), c))
            .collect();
        let (all, truncated) = walk_dag(&["c2".to_owned()], 10, |id| known.get(id).cloned());
        assert_eq!((all.len(), truncated), (2, false));
        let (capped, truncated) = walk_dag(&["c2".to_owned()], 1, |id| known.get(id).cloned());
        assert_eq!((capped.len(), truncated), (1, true));
    }

    #[test]
    fn merge_messages_name_source_and_target() {
        let parse = parse_merge_message;
        let pair = |s: &str, t: Option<&str>| Some((s.to_owned(), t.map(str::to_owned)));
        assert_eq!(
            parse("merge feat/deps into feat/new-project"),
            pair("feat/deps", Some("feat/new-project"))
        );
        assert_eq!(
            parse("Merge branch 'feat/x' into main"),
            pair("feat/x", Some("main"))
        );
        assert_eq!(parse("Merge branch 'feat/x'"), pair("feat/x", None));
        assert_eq!(
            parse("Merge remote-tracking branch 'origin/main' into feat/y"),
            pair("origin/main", Some("feat/y"))
        );
        assert_eq!(
            parse("Merge pull request #12 from octo/feature-z"),
            pair("octo/feature-z", None)
        );
        assert_eq!(
            parse("MERGE feat/a INTO main\n\nbody text"),
            pair("feat/a", Some("main"))
        );
        assert_eq!(parse("merge conflicts resolved"), None);
        assert_eq!(parse("fix: things"), None);
        assert_eq!(parse("merge"), None);
    }

    #[test]
    fn git_refs_reject_flag_injection_and_ranges() {
        for ok in [
            "HEAD",
            "main",
            "origin/main",
            "HEAD~3",
            "HEAD^2",
            "v1.2.3",
            "feat/x-y_z",
            "a1b2c3d",
            "main@{1}",
        ] {
            assert!(validate_git_ref(ok).is_ok(), "{ok}");
        }
        let long = "a".repeat(MAX_GIT_REF_LEN + 1);
        for bad in [
            "",
            "-n1",
            "--output=/tmp/x",
            "--upload-pack=evil",
            "main..evil",
            "main...evil",
            "a\0b",
            "a\nb",
            "a\tb",
            "a b",
            "$(rm -rf /)",
            "x;y",
            "a|b",
            "HEAD:path",
            long.as_str(),
        ] {
            let err = validate_git_ref(bad).unwrap_err();
            assert_eq!(err.status, StatusCode::BAD_REQUEST, "{bad:?}");
        }
    }

    #[test]
    fn shas_must_be_7_to_40_hex() {
        for ok in ["abcdef1", "ABCDEF0123", "f".repeat(40).as_str()] {
            assert!(validate_sha(ok).is_ok(), "{ok}");
        }
        for bad in [
            "abc",
            "abcdef",
            "f".repeat(41).as_str(),
            "ghijklm",
            "-abcdef1",
            "abcdef1 ",
            "HEAD",
            "abcdef1..",
            "abc\0def1",
        ] {
            let err = validate_sha(bad).unwrap_err();
            assert_eq!(err.status, StatusCode::BAD_REQUEST, "{bad:?}");
        }
    }

    #[test]
    fn unified_patch_parses_hunks_renames_and_tricky_lines() {
        let patch = "\
diff --git a/src/q.sql b/src/q.sql
index 111..222 100644
--- a/src/q.sql
+++ b/src/q.sql
@@ -1,3 +1,3 @@ fn main
 select 1;
--- old comment
+-- new comment
 \\ not a marker
\\ No newline at end of file
diff --git a/old name.txt b/new name.txt
similarity index 90%
rename from old name.txt
rename to new name.txt
diff --git a/img.png b/img.png
new file mode 100644
Binary files /dev/null and b/img.png differ
";
        let files = parse_patch(patch);
        assert_eq!(files.len(), 3);
        let sql = files[0].to_json();
        assert_eq!(sql["path"], json!("src/q.sql"));
        assert_eq!(sql["status"], json!("modified"));
        assert_eq!(sql["old_path"], Value::Null);
        assert_eq!(
            (sql["additions"].clone(), sql["deletions"].clone()),
            (json!(1), json!(1))
        );
        let kinds: Vec<&str> = sql["diff_lines"]
            .as_array()
            .unwrap()
            .iter()
            .map(|l| l["kind"].as_str().unwrap())
            .collect();
        assert_eq!(kinds, ["gap", "ctx", "del", "add", "ctx"]);
        assert_eq!(sql["diff_lines"][2]["text"], json!("-- old comment"));
        assert_eq!(sql["diff_lines"][3]["highlights"], json!([]));

        let renamed = files[1].to_json();
        assert_eq!(renamed["status"], json!("renamed"));
        assert_eq!(renamed["path"], json!("new name.txt"));
        assert_eq!(renamed["old_path"], json!("old name.txt"));

        let binary = files[2].to_json();
        assert_eq!(binary["status"], json!("added"));
        assert_eq!(binary["binary"], json!(true));
        assert_eq!(unquote("\"a/sp\\\"ace\\tx\""), "a/sp\"ace\tx");
    }

    /// Fresh scratch dir (pid + name; no clock reads).
    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir()
            .join("sace-history-api-tests")
            .join(format!("{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn git(dir: &FsPath, args: &[&str]) -> String {
        let out = sace_host::command("git")
            .arg("-C")
            .arg(dir)
            .args([
                "-c",
                "user.name=Ada Lovelace",
                "-c",
                "user.email=ada@example.com",
                "-c",
                "commit.gpgsign=false",
                "-c",
                "core.hooksPath=/dev/null",
            ])
            .args(args)
            .env("GIT_AUTHOR_DATE", "1700000000 +0000")
            .env("GIT_COMMITTER_DATE", "1700000000 +0000")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    #[test]
    fn git_history_and_commit_diff_from_a_real_repository() {
        let dir = scratch("git-log-diff");
        git(&dir, &["init", "-q", "-b", "main"]);
        let lines: String = (0..12)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(dir.join("a.txt"), "one\ntwo\nthree\n").unwrap();
        std::fs::write(dir.join("b.txt"), &lines).unwrap();
        std::fs::write(dir.join("old.txt"), "bye\nnow\n").unwrap();
        git(&dir, &["add", "-A"]);
        git(&dir, &["commit", "-q", "-m", "feat: first"]);
        let first = git(&dir, &["rev-parse", "HEAD"]);

        std::fs::write(dir.join("a.txt"), "one\nTWO\nthree\n").unwrap();
        git(&dir, &["mv", "b.txt", "c.txt"]);
        git(&dir, &["rm", "-q", "old.txt"]);
        std::fs::write(dir.join("new.txt"), "hello\n").unwrap();
        git(&dir, &["add", "-A"]);
        git(
            &dir,
            &["commit", "-q", "-m", "feat: second\n\nLonger body line."],
        );
        let second = git(&dir, &["rev-parse", "HEAD"]);
        git(&dir, &["branch", "feat/side", &first]);

        // Page 1 of 2, then the initial commit.
        let head = git_log_page(&dir, "sace", "HEAD", 0, 1).unwrap();
        assert_eq!(head["has_git"], json!(true));
        assert_eq!(head["total_commits"], json!(2));
        assert_eq!(head["has_more"], json!(true));
        assert_eq!(head["next_cursor"], json!("1"));
        let tip = &head["commits"][0];
        assert_eq!(tip["sha"], json!(second));
        assert_eq!(tip["short_sha"], json!(&second[..7]));
        assert_eq!(tip["parents"], json!([first]));
        assert_eq!(tip["is_merge"], json!(false));
        assert_eq!(tip["author"], json!("Ada Lovelace"));
        assert_eq!(tip["timestamp_ms"], json!(1_700_000_000_000_u64));
        assert_eq!(tip["subject"], json!("feat: second"));
        assert!(
            tip["refs"]
                .as_array()
                .unwrap()
                .contains(&json!("HEAD -> main")),
            "{tip}"
        );
        let names: Vec<&str> = head["branches"]
            .as_array()
            .unwrap()
            .iter()
            .map(|b| b["name"].as_str().unwrap())
            .collect();
        assert!(
            names.contains(&"main") && names.contains(&"feat/side"),
            "{names:?}"
        );

        let rest = git_log_page(&dir, "sace", "HEAD", 1, 100).unwrap();
        assert_eq!(rest["has_more"], json!(false));
        assert_eq!(rest["next_cursor"], Value::Null);
        assert_eq!(rest["commits"][0]["sha"], json!(first));
        assert_eq!(rest["commits"][0]["parents"], json!([]));
        let side = git_log_page(&dir, "sace", "feat/side", 0, 10).unwrap();
        assert_eq!(side["total_commits"], json!(1));

        let missing = git_log_page(&dir, "sace", "nope", 0, 10).unwrap_err();
        assert_eq!(missing.status, StatusCode::NOT_FOUND);

        // Structured diff of the second commit (short SHA accepted).
        let diff = git_commit_diff(&dir, &second[..7]).unwrap();
        assert_eq!(diff["source"], json!("git"));
        assert_eq!(diff["sha"], json!(second));
        assert_eq!(diff["subject"], json!("feat: second"));
        assert_eq!(diff["body"], json!("Longer body line."));
        assert_eq!(diff["truncated"], json!(false));
        let files = diff["files"].as_array().unwrap();
        let file = |path: &str| {
            files
                .iter()
                .find(|f| f["path"] == json!(path))
                .unwrap_or_else(|| panic!("{path} missing from {diff}"))
        };
        let modified = file("a.txt");
        assert_eq!(modified["status"], json!("modified"));
        assert_eq!(modified["additions"], json!(1));
        assert_eq!(modified["deletions"], json!(1));
        let rows: Vec<(&str, &str)> = modified["diff_lines"]
            .as_array()
            .unwrap()
            .iter()
            .map(|l| (l["kind"].as_str().unwrap(), l["text"].as_str().unwrap()))
            .collect();
        assert_eq!(rows[0].0, "gap");
        assert_eq!(
            &rows[1..],
            [
                ("ctx", "one"),
                ("del", "two"),
                ("add", "TWO"),
                ("ctx", "three")
            ]
        );
        assert_eq!(file("c.txt")["status"], json!("renamed"));
        assert_eq!(file("c.txt")["old_path"], json!("b.txt"));
        assert_eq!(file("old.txt")["status"], json!("deleted"));
        assert_eq!(file("old.txt")["deletions"], json!(2));
        assert_eq!(file("new.txt")["status"], json!("added"));
        assert_eq!(file("new.txt")["additions"], json!(1));

        let unknown =
            git_commit_diff(&dir, "0123456789abcdef0123456789abcdef01234567").unwrap_err();
        assert_eq!(unknown.status, StatusCode::NOT_FOUND);

        // The byte cap cuts Git off without hanging.
        let capped = run_git(&dir, &["show", "--no-color", &second], 10).unwrap();
        assert_eq!((capped.stdout.len(), capped.truncated), (10, true));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn empty_repository_and_missing_checkout_are_not_errors() {
        let dir = scratch("git-empty");
        git(&dir, &["init", "-q", "-b", "main"]);
        let empty = git_log_page(&dir, "sace", "HEAD", 0, 100).unwrap();
        assert_eq!(empty["total_commits"], json!(0));
        assert_eq!(empty["commits"], json!([]));
        assert_eq!(empty["has_more"], json!(false));

        let none = no_git_body("sace", "HEAD");
        assert_eq!(none["has_git"], json!(false));
        assert_eq!(none["total_commits"], json!(0));
        assert_eq!(none["commits"], json!([]));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
