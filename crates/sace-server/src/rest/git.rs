//! Git sync endpoints (#58): `GET /v1/repos/{repo}/git/status` and
//! `POST /v1/repos/{repo}/git/pull`, generic over [`RestBackend`] like the rest of the REST layer.

use super::{
    RestBackend, RestError, RestResult, authorize, blocking, ok_json, parse_body, path_error,
    query_error,
};
use crate::AppState;
use crate::auth::AgentClaims;
use crate::auth::Role;
use axum::body::Bytes;
use axum::extract::rejection::{PathRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use sace_engine::ObjectStore;
use sace_engine::StoreError;
use sace_git::GitBridgeError;
use sace_mcp::repo_config::GitBridge;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::sync::Arc;

/// Default active SACE branch.
const DEFAULT_TARGET_REF: &str = "main";

/// Default SACE mirror ref of `origin/main`.
const DEFAULT_TRACKING_REF: &str = "origin-main";

/// Default Git remote.
const DEFAULT_REMOTE: &str = "origin";

/// Default Git branch on the remote.
const DEFAULT_BRANCH: &str = "main";

/// Longest accepted ref / remote / branch / revision name.
const MAX_NAME_LEN: usize = 255;

/// `?target_ref=main&tracking_ref=origin-main` (`GET /v1/repos/{repo}/git/status`).
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GitStatusQuery {
    /// Active SACE branch (default `main`).
    pub target_ref: Option<String>,
    /// SACE mirror of the Git remote branch (default `origin-main`).
    pub tracking_ref: Option<String>,
}

/// `GET /v1/repos/{repo}/git/status` result. `tracking_commit_id`, `last_synced_git_sha` and the
/// ancestry fields are `null` when the tracking ref (or its Git cursor) does not exist yet.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GitStatus {
    pub target_ref: String,
    pub target_commit_id: String,
    pub tracking_ref: String,
    pub tracking_commit_id: Option<String>,
    /// Git SHA the tracking ref was last synced from (its persisted Git cursor).
    pub last_synced_git_sha: Option<String>,
    /// Whether every tracking-ref commit is already merged into `target_ref`.
    pub tracking_is_ancestor_of_target: Option<bool>,
    /// Commits reachable from `target_ref` but not from `tracking_ref` (not yet on the remote).
    pub target_ahead_commits: Option<u64>,
}

/// `POST /v1/repos/{repo}/git/pull` body; every field is optional (an empty body means all
/// defaults): `{ "remote": "origin", "branch": "main", "tracking_ref": "origin-main",
/// "target_ref": "main", "from": null, "fetch": true }`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GitPullRequest {
    pub remote: Option<String>,
    pub branch: Option<String>,
    pub tracking_ref: Option<String>,
    pub target_ref: Option<String>,
    /// Git revision to sync from instead of the tracking ref's recorded cursor.
    pub from: Option<String>,
    pub fetch: Option<bool>,
}

/// [`GitPullRequest`] with defaults applied and every name validated.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GitPullParams {
    pub remote: String,
    pub branch: String,
    pub tracking_ref: String,
    pub target_ref: String,
    pub from: Option<String>,
    pub fetch: bool,
}

impl GitPullRequest {
    /// Apply defaults (`origin`, `main`, `origin-main`, `main`, no `from`, `fetch: true`).
    ///
    /// # Errors
    ///
    /// `400` for a blank, over-long, control-character or option-like (`-x`) name, and when
    /// `tracking_ref` equals `target_ref` (the mirror must never be the active branch).
    pub fn resolve(self) -> Result<GitPullParams, RestError> {
        self.resolve_with(&GitBridge::default())
    }

    /// [`Self::resolve`] where the repo's `[bridges.git]` (#142) replaces the built-in defaults
    /// of the fields the request omits.
    pub fn resolve_with(self, bridge: &GitBridge) -> Result<GitPullParams, RestError> {
        let or = |v: &Option<String>, builtin: &str| v.clone().unwrap_or_else(|| builtin.into());
        let remote = name_param(self.remote, "remote", &or(&bridge.remote, DEFAULT_REMOTE))?;
        let branch = name_param(self.branch, "branch", &or(&bridge.branch, DEFAULT_BRANCH))?;
        let default_tracking = bridge.tracking_ref.clone().unwrap_or_else(|| {
            if remote == DEFAULT_REMOTE && branch == DEFAULT_BRANCH {
                DEFAULT_TRACKING_REF.into()
            } else {
                format!("{remote}-{branch}")
            }
        });
        let params = GitPullParams {
            remote,
            branch,
            tracking_ref: name_param(self.tracking_ref, "tracking_ref", &default_tracking)?,
            target_ref: name_param(self.target_ref, "target_ref", DEFAULT_TARGET_REF)?,
            from: self
                .from
                .map(|from| name_param(Some(from), "from", ""))
                .transpose()?,
            fetch: self.fetch.unwrap_or(true),
        };
        if params.tracking_ref == params.target_ref {
            return Err(RestError::bad_request(format!(
                "tracking_ref and target_ref must differ (both `{}`)",
                params.target_ref
            )));
        }
        Ok(params)
    }
}

/// A ref / remote / branch / revision name, `default` when absent. Blank, over-long,
/// control-character and option-like (`-x`) names are `400`: they reach `git` argv and ref
/// lookups.
fn name_param(value: Option<String>, field: &str, default: &str) -> Result<String, RestError> {
    let Some(value) = value else {
        return Ok(default.to_string());
    };
    let value = value.trim();
    if value.is_empty()
        || value.len() > MAX_NAME_LEN
        || value.starts_with('-')
        || value.chars().any(char::is_control)
    {
        return Err(RestError::bad_request(format!(
            "`{field}` must be a non-blank name of at most {MAX_NAME_LEN} bytes that does not \
             start with `-`"
        )));
    }
    Ok(value.to_string())
}

/// Sync status of `target_ref` against `tracking_ref` read from `store`.
///
/// A missing `tracking_ref` is not an error: its commit and the ancestry fields are `None`;
/// `last_synced_git_sha` is the ref's recorded Git cursor (`ObjectStore::get_git_ref_cursor`).
///
/// # Errors
///
/// `404` when `target_ref` does not resolve; `500` when the commit DAG cannot be walked.
pub(super) fn status_from_store<S: ObjectStore + ?Sized>(
    store: &S,
    target_ref: &str,
    tracking_ref: &str,
) -> Result<GitStatus, RestError> {
    let target_commit_id = store
        .get_ref(target_ref)
        .map_err(|e| RestError::not_found(format!("cannot resolve ref `{target_ref}`: {e}")))?;
    let tracking_commit_id = store.get_ref(tracking_ref).ok();
    // The Git cursor (#55) is informational: an unreadable cursor reports `null`, not `500`.
    let last_synced_git_sha = store
        .get_git_ref_cursor(tracking_ref)
        .ok()
        .flatten()
        .map(|(git_sha, _commit_id)| git_sha);
    let history = |commit_id: &str| {
        store.ancestors(commit_id).map_err(|e| {
            RestError::internal(format!("cannot walk the history of `{commit_id}`: {e}"))
        })
    };
    let (tracking_is_ancestor_of_target, target_ahead_commits) = match &tracking_commit_id {
        None => (None, None),
        Some(tracking) => {
            let target_history = history(&target_commit_id)?;
            let tracking_history = history(tracking)?;
            let ahead = target_history.difference(&tracking_history).count();
            (
                Some(target_history.contains(tracking)),
                Some(u64::try_from(ahead).unwrap_or(u64::MAX)),
            )
        }
    };
    Ok(GitStatus {
        target_ref: target_ref.to_string(),
        target_commit_id,
        tracking_ref: tracking_ref.to_string(),
        tracking_commit_id,
        last_synced_git_sha,
        tracking_is_ancestor_of_target,
        target_ahead_commits,
    })
}

/// `GET /v1/repos/{repo}/git/status` (`Read`): `{ "ok": true, "repo", ...GitStatus }`; `404`
/// when `target_ref` does not exist, `null` tracking fields when `tracking_ref` does not.
pub(super) async fn git_status<B: RestBackend>(
    State(backend): State<B>,
    headers: HeaderMap,
    path: Result<Path<String>, PathRejection>,
    query: Result<Query<GitStatusQuery>, QueryRejection>,
) -> RestResult {
    let Path(repo_id) = path.map_err(|e| path_error(&e))?;
    authorize(&backend, &headers, Role::Read, Some(&repo_id))?;
    let Query(query) = query.map_err(|e| query_error(&e))?;
    let target_ref = name_param(query.target_ref, "target_ref", DEFAULT_TARGET_REF)?;
    let repo = repo_id.clone();
    let status = blocking(backend, move |b| {
        let bridge = b.git_defaults(&repo)?;
        let default_tracking = bridge.export_target().tracking_ref;
        let tracking_ref = name_param(query.tracking_ref, "tracking_ref", &default_tracking)?;
        b.git_status(&repo, &target_ref, &tracking_ref)
    })
    .await?;
    let mut body = serde_json::to_value(&status)
        .map_err(|e| RestError::internal(format!("cannot encode git status: {e}")))?;
    if let Some(fields) = body.as_object_mut() {
        fields.insert("ok".to_string(), Value::Bool(true));
        fields.insert("repo".to_string(), Value::String(repo_id));
    }
    Ok(ok_json(StatusCode::OK, body))
}

/// `POST /v1/repos/{repo}/git/pull` (`Commit` / `Admin`), body [`GitPullRequest`]: runs
/// `pull_from_git` as the caller's `agent_id` on the blocking pool (other repos keep serving).
/// Answers with [`pull_response`].
pub(super) async fn git_pull<B: RestBackend>(
    State(backend): State<B>,
    headers: HeaderMap,
    path: Result<Path<String>, PathRejection>,
    body: Bytes,
) -> RestResult {
    let Path(repo_id) = path.map_err(|e| path_error(&e))?;
    let claims = authorize(&backend, &headers, Role::Commit, Some(&repo_id))?;
    let request = parse_body::<GitPullRequest>(&body, true)?;
    let repo = repo_id.clone();
    let report = blocking(backend, move |b| {
        let params = request.resolve_with(&b.git_defaults(&repo)?)?;
        b.git_pull(&repo, &claims, &params)
    })
    .await?;
    Ok(pull_response(&repo_id, &report))
}

/// `POST /v1/repos/{repo}/git/pr` (`Commit` / `Admin`), exporting from this repo's registered root.
pub(super) async fn git_pr<B: RestBackend>(
    State(backend): State<B>,
    headers: HeaderMap,
    path: Result<Path<String>, PathRejection>,
    body: Bytes,
) -> RestResult {
    let Path(repo_id) = path.map_err(|e| path_error(&e))?;
    let claims = authorize(&backend, &headers, Role::Commit, Some(&repo_id))?;
    let params = parse_body::<serde_json::Map<String, Value>>(&body, true)?;
    let mut request =
        serde_json::from_value::<sace_git::pr::ExportPrRequest>(Value::Object(params))
            .map_err(|e| RestError::bad_request(format!("invalid JSON body: {e}")))?;
    request.authenticated_exporter = Some(claims.agent_id);
    let repo = repo_id.clone();
    let report = blocking(backend, move |b| b.git_pr(&repo, &request)).await?;
    Ok(ok_json(
        StatusCode::OK,
        json!({ "ok": true, "repo": repo_id, "report": report }),
    ))
}

/// `200 { "ok": true, "repo", "report": PullReport }`, or `409 { "ok": false, "error": {
/// "code": "merge_conflict", "message" }, "repo", "report" }` when the merge stopped on
/// symbol conflicts (`merged == false`, non-empty `conflicts`): the tracking ref is synced,
/// `target_ref` is untouched, and `report.conflicts` lists what to resolve with
/// `merge_branches(resolutions)`.
fn pull_response(repo_id: &str, report: &Value) -> Response {
    let conflicts = report
        .get("conflicts")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    let merged = report
        .get("merged")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if !merged && conflicts > 0 {
        ok_json(
            StatusCode::CONFLICT,
            json!({
                "ok": false,
                "error": {
                    "code": "merge_conflict",
                    "message": format!(
                        "{conflicts} conflict(s) merging the tracking ref; target_ref is \
                         unchanged (resolve with merge_branches resolutions)"
                    ),
                },
                "repo": repo_id,
                "report": report,
            }),
        )
    } else {
        ok_json(
            StatusCode::OK,
            json!({ "ok": true, "repo": repo_id, "report": report }),
        )
    }
}

/// Merge retries after losing a CAS race on `target_ref` to concurrent agents.
const PULL_MAX_CAS_RETRIES: usize = 8;

/// [`sace_git::pull_from_git_advancing_worktree`] into the registered `repo_root`, which backs
/// [`DEFAULT_TARGET_REF`] (#95): after the pull that checkout is fast-forwarded to the pulled Git
/// commit, so `run_tests` never overlays the pulled symbols onto stale unmodelled files
/// (`.lean`, `.qnt`, fixtures, `Cargo.lock`). Runs under the repo's writer lock, so concurrent
/// pulls never race on the checkout.
fn pull_into_repo_root(
    store: &mut dyn ObjectStore,
    adapter: &dyn sace_engine::LanguageAdapter,
    repo_root: &std::path::Path,
    opts: &sace_git::PullOptions<'_>,
) -> Result<sace_git::PullReport, GitBridgeError> {
    sace_git::pull_from_git_advancing_worktree(store, adapter, repo_root, opts, DEFAULT_TARGET_REF)
}

/// Production [`RestBackend::git_pull`]: `git fetch` outside every lock (a slow remote never
/// stalls this repo's writers), then `sace_git::pull_from_git` on the repo's ONE writer
/// connection from its registered `repo_root`, authored by the caller, then that checkout is
/// fast-forwarded to the pulled commit ([`pull_into_repo_root`], #95). A merge / fast-forward
/// that moved `target_ref` is published as a `commit` event so SSE subscribers see the new HEAD.
pub(super) fn pull_on_runtime(
    state: &AppState,
    repo_id: &str,
    claims: &AgentClaims,
    params: &GitPullParams,
) -> Result<Value, RestError> {
    let handle = super::repo_handle(state, repo_id)?;
    let repo_root = handle.entry().repo_root.clone().ok_or_else(|| {
        RestError::conflict(format!(
            "repo `{repo_id}` has no registered repo_root to pull Git into"
        ))
    })?;
    let fetch = if params.fetch {
        git_fetch(&repo_root, &params.remote, &params.branch).map(Some)
    } else {
        Ok(None)
    };
    let opts = sace_git::PullOptions {
        remote: &params.remote,
        remote_branch: &params.branch,
        tracking_ref: &params.tracking_ref,
        target_ref: &params.target_ref,
        from: params.from.as_deref(),
        fetch: params.fetch,
        agent: &claims.agent_id,
        max_cas_retries: PULL_MAX_CAS_RETRIES,
    };
    let adapter = Arc::clone(handle.adapter());
    let pull = fetch.and_then(|tip| {
        let report = if let Some(tip) = tip {
            sace_git::pr::apply_fetched_branch(
                &mut crate::cli::git::RepoGitHost(&handle),
                adapter.as_ref(),
                &repo_root,
                &opts,
                &tip,
                Some(DEFAULT_TARGET_REF),
            )
        } else {
            handle.mcp().with_writer_store(|store| {
                pull_into_repo_root(store, adapter.as_ref(), &repo_root, &opts)
            })
        };
        report.map_err(|error| git_bridge_error(&error))
    });
    let now_ms = sace_engine::Clock::now_ms(&sace_mcp::SystemClock);
    state.status.record_git_pull(repo_id, now_ms);
    let mut report = pull?;
    report.fetched = params.fetch;
    if params.target_ref == "main" && params.tracking_ref == crate::registry::TRACKING_REF {
        state.status.record_git_conflicts(
            repo_id,
            &report.tracking_commit_id,
            report.conflicts.len(),
        );
    }
    if let Some(commit) = &report.merge_commit {
        crate::mcp_http::McpEnv::publish_commit(
            state,
            repo_id,
            &commit.commit_id,
            &claims.agent_id,
            commit.written_symbols.iter().cloned().collect(),
        );
    }
    serde_json::to_value(&report)
        .map_err(|e| RestError::internal(format!("cannot encode pull report: {e}")))
}

/// Fetch the configured branch without the writer. A remote transport failure is a 502.
fn git_fetch(repo_root: &std::path::Path, remote: &str, branch: &str) -> Result<String, RestError> {
    sace_git::pr::fetch_branch(
        repo_root,
        remote,
        branch,
        crate::cli::git::configure_daemon_git,
    )
    .map_err(|error| {
        RestError::new(
            StatusCode::BAD_GATEWAY,
            "git_fetch_failed",
            error.to_string(),
        )
    })
}

/// `pull_from_git` failures: bad input / Git state (unknown revision, missing cursor, clobber
/// guard) is `422`, a CAS race that outlived every retry is `409`, the rest `500`.
fn git_bridge_error(err: &GitBridgeError) -> RestError {
    let message = err.to_string();
    match err {
        GitBridgeError::Invalid(_) | GitBridgeError::Git(_) => {
            RestError::new(StatusCode::UNPROCESSABLE_ENTITY, "pull_rejected", message)
        }
        GitBridgeError::Store(StoreError::CasFailed { .. }) => RestError::conflict(message),
        _ => RestError::internal(message),
    }
}

/// Export through the repo's existing writer, like `git_pull`, to serialize tracking-ref
/// and provenance changes with other Git operations.
pub(super) fn export_pr_on_runtime(
    state: &AppState,
    repo_id: &str,
    request: &sace_git::pr::ExportPrRequest,
) -> Result<sace_git::pr::ExportPrReport, RestError> {
    let handle = super::repo_handle(state, repo_id)?;
    let entry = handle.entry();
    let root = entry.repo_root.as_deref().ok_or_else(|| {
        RestError::conflict(format!(
            "repo `{repo_id}` has no registered repo_root for PR export"
        ))
    })?;
    // `[bridges.git]` (#142, overlaid by local.toml); an invalid local.toml refuses the export
    // rather than pushing to the built-in branch.
    let defaults = state.git_defaults(repo_id)?.export_target();
    let report = sace_git::pr::export_pr_with_host(
        &mut crate::cli::git::RepoGitHost(&handle),
        handle.adapter().as_ref(),
        root,
        request,
        &defaults,
        request.authenticated_exporter.as_deref(),
        |_, _| Ok(((), None)),
    );
    report.map(|(report, ())| report).map_err(|error| {
        let message = error.to_string();
        match error {
            GitBridgeError::Invalid(_) | GitBridgeError::Adapter(_) => RestError::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "export_pr_rejected",
                message,
            ),
            GitBridgeError::Git(_) => {
                RestError::new(StatusCode::BAD_GATEWAY, "export_pr_git_failed", message)
            }
            GitBridgeError::Store(StoreError::RefNotFound(_)) => RestError::not_found(message),
            GitBridgeError::Store(StoreError::CasFailed { .. }) => RestError::conflict(message),
            GitBridgeError::Store(_) | GitBridgeError::Io(_) => RestError::internal(message),
        }
    })
}

#[cfg(test)]
mod tests {
    //! Route, RBAC and status/conflict mapping against a fake backend whose `git_status` reads a
    //! real in-memory commit DAG.
    use super::*;
    use crate::auth::AgentClaims;
    use crate::rest::{BeginTxRequest, Readiness, RegisterRepoRequest, RepoSummary, router};
    use crate::tx_store::DurableTxMeta;
    use axum::Router;
    use axum::body::Body;
    use axum::http::{Request, header};
    use http_body_util::BodyExt;
    use sace_engine::MemoryStore;
    use sace_model::Commit;
    use std::collections::BTreeSet;
    use std::sync::{Arc, Mutex};
    use tower::ServiceExt;

    type PullCall = (String, String, GitPullParams);

    #[derive(Clone, Default)]
    struct GitFake {
        store: Arc<Mutex<MemoryStore>>,
        pulls: Arc<Mutex<Vec<PullCall>>>,
        exports: Arc<Mutex<Vec<sace_git::pr::ExportPrRequest>>>,
    }

    impl GitFake {
        fn pulls(&self) -> Vec<PullCall> {
            self.pulls.lock().unwrap().clone()
        }
    }

    fn claims(agent_id: &str, role: Role) -> AgentClaims {
        AgentClaims {
            agent_id: agent_id.to_string(),
            role,
            repos: vec!["alpha".to_string()],
            allow_paths: Vec::new(),
            deny_paths: Vec::new(),
            allow_protected: false,
        }
    }

    impl RestBackend for GitFake {
        fn authenticate(&self, bearer_token: &str) -> Option<AgentClaims> {
            match bearer_token {
                "reader-tok" => Some(claims("reader", Role::Read)),
                "committer-tok" => Some(claims("agent-a", Role::Commit)),
                "admin-tok" => Some(claims("admin", Role::Admin)),
                _ => None,
            }
        }

        fn readiness(&self) -> Result<Readiness, RestError> {
            Ok(Readiness {
                repo_count: 1,
                token_count: 3,
            })
        }

        fn list_repos(&self) -> Vec<RepoSummary> {
            Vec::new()
        }

        fn register_repo(&self, _request: &RegisterRepoRequest) -> Result<RepoSummary, RestError> {
            Err(RestError::forbidden("not in this fake"))
        }

        fn call_tool(
            &self,
            _repo_id: &str,
            _claims: &AgentClaims,
            _tool: &str,
            _params: &Value,
        ) -> Result<Value, RestError> {
            Err(RestError::forbidden("not in this fake"))
        }

        fn begin_tx(
            &self,
            _repo_id: &str,
            _claims: &AgentClaims,
            _request: &BeginTxRequest,
        ) -> Result<DurableTxMeta, RestError> {
            Err(RestError::forbidden("not in this fake"))
        }

        fn get_tx(&self, _repo_id: &str, tx_id: &str) -> Result<DurableTxMeta, RestError> {
            Err(RestError::not_found(format!(
                "transaction not found: {tx_id}"
            )))
        }

        fn heartbeat_tx(&self, repo_id: &str, tx_id: &str) -> Result<DurableTxMeta, RestError> {
            self.get_tx(repo_id, tx_id)
        }

        fn abort_tx(&self, repo_id: &str, tx_id: &str) -> Result<DurableTxMeta, RestError> {
            self.get_tx(repo_id, tx_id)
        }

        fn git_status(
            &self,
            _repo_id: &str,
            target_ref: &str,
            tracking_ref: &str,
        ) -> Result<GitStatus, RestError> {
            let store = self.store.lock().unwrap();
            status_from_store(&*store, target_ref, tracking_ref)
        }

        fn git_pull(
            &self,
            repo_id: &str,
            claims: &AgentClaims,
            params: &GitPullParams,
        ) -> Result<Value, RestError> {
            self.pulls.lock().unwrap().push((
                repo_id.to_string(),
                claims.agent_id.clone(),
                params.clone(),
            ));
            if params.branch == "conflicted" {
                Ok(json!({
                    "fetched": params.fetch,
                    "sync": { "git_to": "b".repeat(40) },
                    "merged": false,
                    "merge_commit": null,
                    "conflicts": [{ "symbol_id": "sym_x", "kind": "symbol" }],
                }))
            } else {
                Ok(json!({
                    "fetched": params.fetch,
                    "sync": { "git_to": "b".repeat(40) },
                    "merged": true,
                    "merge_commit": "c9",
                    "conflicts": [],
                }))
            }
        }

        fn git_pr(
            &self,
            repo_id: &str,
            request: &sace_git::pr::ExportPrRequest,
        ) -> Result<sace_git::pr::ExportPrReport, RestError> {
            assert_eq!(repo_id, "alpha");
            self.exports.lock().unwrap().push(request.clone());
            Ok(sace_git::pr::ExportPrReport {
                base_git_sha: "a".repeat(40),
                base_commit_id: "base".to_string(),
                target_commit_id: "target".to_string(),
                dry_run: request.dry_run,
                pushed: false,
                receipts_recorded: 0,
                slices: Vec::new(),
            })
        }
    }

    fn commit(store: &mut MemoryStore, parents: &[&str], seq: u64) -> String {
        let parents = parents.iter().map(ToString::to_string).collect();
        let commit = Commit::new(parents, format!("snap{seq}"), "agent", seq, BTreeSet::new());
        ObjectStore::put_commit(store, commit).unwrap()
    }

    /// `c1 <- c2 <- c3` on `main`, `origin-main` at `c1`, `diverged` at `side` (child of `c1`).
    fn history() -> (GitFake, [String; 4]) {
        let fake = GitFake::default();
        let ids = {
            let mut store = fake.store.lock().unwrap();
            let c1 = commit(&mut store, &[], 1);
            let c2 = commit(&mut store, &[&c1], 2);
            let c3 = commit(&mut store, &[&c2], 3);
            let side = commit(&mut store, &[&c1], 4);
            store.cas_ref("main", None, c3.clone()).unwrap();
            store.cas_ref("origin-main", None, c1.clone()).unwrap();
            store.cas_ref("diverged", None, side.clone()).unwrap();
            store
                .record_git_ref_cursor("origin-main", &"a".repeat(40), &c1)
                .unwrap();
            [c1, c2, c3, side]
        };
        (fake, ids)
    }

    async fn send(
        app: &Router,
        method: &str,
        uri: &str,
        token: Option<&str>,
        body: Option<&str>,
    ) -> (StatusCode, Value) {
        let mut request = Request::builder().method(method).uri(uri);
        if let Some(token) = token {
            request = request.header(header::AUTHORIZATION, format!("Bearer {token}"));
        }
        let body = body.map_or_else(Body::empty, |b| Body::from(b.to_string()));
        let response = app
            .clone()
            .oneshot(request.body(body).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    #[tokio::test]
    async fn git_pr_route_requires_commit_and_returns_export_report() {
        let fake = GitFake::default();
        let app = router::<GitFake>().with_state(fake.clone());
        let uri = "/v1/repos/alpha/git/pr";
        let (status, _) = send(&app, "POST", uri, Some("reader-tok"), None).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, _) = send(
            &app,
            "POST",
            "/v1/repos/beta/git/pr",
            Some("committer-tok"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        for invalid in [
            r#"{"repo":"/tmp"}"#,
            r#"{"authenticated_exporter":"admin"}"#,
            "[]",
        ] {
            let (status, _) = send(&app, "POST", uri, Some("committer-tok"), Some(invalid)).await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
        }
        assert!(fake.exports.lock().unwrap().is_empty());

        let request = json!({
            "ref": "feature",
            "commits": ["c1"],
            "agent": "selected-author",
            "stack": true,
            "groups": [["src/lib.rs"]],
            "branch_prefix": "sace/example",
            "title": "Example",
            "draft": true,
            "dry_run": true,
            "push": true,
            "open_pr": true,
        });
        let request_json = request.to_string();
        let (status, body) = send(
            &app,
            "POST",
            uri,
            Some("committer-tok"),
            Some(&request_json),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            body,
            json!({
                "ok": true,
                "repo": "alpha",
                "report": {
                    "base_git_sha": "a".repeat(40),
                    "base_commit_id": "base",
                    "target_commit_id": "target",
                    "dry_run": true,
                    "pushed": false,
                    "receipts_recorded": 0,
                    "slices": [],
                }
            })
        );
        let (status, _) = send(&app, "POST", uri, Some("admin-tok"), None).await;
        assert_eq!(status, StatusCode::OK);
        let exports = fake.exports.lock().unwrap();
        assert_eq!(exports.len(), 2);
        assert_eq!(serde_json::to_value(&exports[0]).unwrap(), request);
        assert_eq!(
            exports[0].authenticated_exporter.as_deref(),
            Some("agent-a")
        );
        assert_eq!(exports[1].authenticated_exporter.as_deref(), Some("admin"));
    }

    #[test]
    fn pull_request_defaults_and_validation() {
        let params = GitPullRequest::default().resolve().unwrap();
        assert_eq!(
            params,
            GitPullParams {
                remote: "origin".to_string(),
                branch: "main".to_string(),
                tracking_ref: "origin-main".to_string(),
                target_ref: "main".to_string(),
                from: None,
                fetch: true,
            }
        );
        for bad in [
            GitPullRequest {
                remote: Some("--upload-pack=evil".to_string()),
                ..GitPullRequest::default()
            },
            GitPullRequest {
                branch: Some("  ".to_string()),
                ..GitPullRequest::default()
            },
            GitPullRequest {
                from: Some("abc\n123".to_string()),
                ..GitPullRequest::default()
            },
            GitPullRequest {
                tracking_ref: Some("x".repeat(MAX_NAME_LEN + 1)),
                ..GitPullRequest::default()
            },
            GitPullRequest {
                tracking_ref: Some("main".to_string()),
                ..GitPullRequest::default()
            },
        ] {
            let err = bad.clone().resolve().unwrap_err();
            assert_eq!(err.status, StatusCode::BAD_REQUEST, "{bad:?}");
        }
    }

    #[test]
    fn pull_defaults_come_from_bridges_git_and_explicit_fields_still_win() {
        let bridge = GitBridge {
            remote: Some("upstream".to_string()),
            branch: Some("master".to_string()),
            tracking_ref: None,
            ..GitBridge::default()
        };
        let params = GitPullRequest::default().resolve_with(&bridge).unwrap();
        assert_eq!(params.remote, "upstream");
        assert_eq!(params.branch, "master");
        assert_eq!(params.tracking_ref, "upstream-master");
        let explicit = GitPullRequest {
            branch: Some("release".to_string()),
            ..GitPullRequest::default()
        }
        .resolve_with(&bridge)
        .unwrap();
        assert_eq!(explicit.branch, "release");
        assert_eq!(explicit.tracking_ref, "upstream-release");
        let pinned = GitPullRequest {
            tracking_ref: Some("manual-cursor".into()),
            ..GitPullRequest::default()
        }
        .resolve_with(&bridge)
        .unwrap();
        assert_eq!(pinned.tracking_ref, "manual-cursor");
    }

    #[test]
    fn status_from_store_reports_ancestry_and_missing_tracking_ref() {
        let (fake, [c1, _c2, c3, side]) = history();
        let store = fake.store.lock().unwrap();
        let status = status_from_store(&*store, "main", "origin-main").unwrap();
        assert_eq!(status.target_commit_id, c3);
        assert_eq!(status.tracking_commit_id.as_deref(), Some(c1.as_str()));
        assert_eq!(status.tracking_is_ancestor_of_target, Some(true));
        assert_eq!(status.target_ahead_commits, Some(2));
        assert_eq!(status.last_synced_git_sha, Some("a".repeat(40)));

        let diverged = status_from_store(&*store, "main", "diverged").unwrap();
        assert_eq!(diverged.tracking_commit_id.as_deref(), Some(side.as_str()));
        assert_eq!(diverged.tracking_is_ancestor_of_target, Some(false));
        assert_eq!(diverged.target_ahead_commits, Some(2));

        let missing = status_from_store(&*store, "main", "origin-dev").unwrap();
        assert_eq!(missing.tracking_commit_id, None);
        assert_eq!(missing.tracking_is_ancestor_of_target, None);
        assert_eq!(missing.target_ahead_commits, None);

        let err = status_from_store(&*store, "nope", "origin-main").unwrap_err();
        assert_eq!(err.status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn git_status_route_needs_read_and_degrades_to_nulls() {
        let (fake, [c1, _c2, c3, side]) = history();
        let app = router::<GitFake>().with_state(fake);
        let base = "/v1/repos/alpha/git/status";

        let (status, _) = send(&app, "GET", base, None, None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let (status, _) = send(
            &app,
            "GET",
            "/v1/repos/beta/git/status",
            Some("reader-tok"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        for token in ["reader-tok", "committer-tok", "admin-tok"] {
            let (status, body) = send(&app, "GET", base, Some(token), None).await;
            assert_eq!(status, StatusCode::OK, "{token}: {body}");
            assert_eq!(
                body,
                json!({
                    "ok": true,
                    "repo": "alpha",
                    "target_ref": "main",
                    "target_commit_id": c3,
                    "tracking_ref": "origin-main",
                    "tracking_commit_id": c1,
                    "last_synced_git_sha": "a".repeat(40),
                    "tracking_is_ancestor_of_target": true,
                    "target_ahead_commits": 2,
                })
            );
        }

        let uri = format!("{base}?target_ref=main&tracking_ref=diverged");
        let (status, body) = send(&app, "GET", &uri, Some("reader-tok"), None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["tracking_commit_id"], json!(side));
        assert_eq!(body["tracking_is_ancestor_of_target"], json!(false));

        let uri = format!("{base}?tracking_ref=git/upstream/dev");
        let (status, body) = send(&app, "GET", &uri, Some("reader-tok"), None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        for field in [
            "tracking_commit_id",
            "last_synced_git_sha",
            "tracking_is_ancestor_of_target",
            "target_ahead_commits",
        ] {
            assert_eq!(body[field], Value::Null, "{field}: {body}");
        }

        let (status, body) = send(
            &app,
            "GET",
            &format!("{base}?target_ref=nope"),
            Some("reader-tok"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        for bad in ["?target_ref=-x", "?tracking_ref=", "?ref=main"] {
            let (status, body) = send(
                &app,
                "GET",
                &format!("{base}{bad}"),
                Some("reader-tok"),
                None,
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}: {body}");
        }
    }

    #[tokio::test]
    async fn git_pull_route_needs_commit_and_maps_conflicts_to_409() {
        let fake = GitFake::default();
        let app = router::<GitFake>().with_state(fake.clone());
        let url = "/v1/repos/alpha/git/pull";

        let (status, _) = send(&app, "POST", url, None, None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let (status, body) = send(&app, "POST", url, Some("reader-tok"), None).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        let (status, _) = send(
            &app,
            "POST",
            "/v1/repos/beta/git/pull",
            Some("committer-tok"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert!(fake.pulls().is_empty());

        // Empty body: every default, run as the caller.
        let (status, body) = send(&app, "POST", url, Some("committer-tok"), None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["ok"], json!(true));
        assert_eq!(body["repo"], json!("alpha"));
        assert_eq!(body["report"]["merged"], json!(true));
        assert_eq!(body["report"]["merge_commit"], json!("c9"));
        assert_eq!(
            fake.pulls()[0],
            (
                "alpha".to_string(),
                "agent-a".to_string(),
                GitPullRequest::default().resolve().unwrap()
            )
        );

        let custom = r#"{"remote":"upstream","branch":"dev","tracking_ref":"git/upstream/dev","target_ref":"main","from":"abc1234","fetch":false}"#;
        let (status, body) = send(&app, "POST", url, Some("admin-tok"), Some(custom)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["report"]["fetched"], json!(false));
        let (_, agent, params) = fake.pulls()[1].clone();
        assert_eq!(agent, "admin");
        assert_eq!(params.remote, "upstream");
        assert_eq!(params.branch, "dev");
        assert_eq!(params.tracking_ref, "git/upstream/dev");
        assert_eq!(params.from.as_deref(), Some("abc1234"));
        assert!(!params.fetch);

        // A symbol conflict is a 409 that still carries the full report.
        let (status, body) = send(
            &app,
            "POST",
            url,
            Some("committer-tok"),
            Some(r#"{"branch":"conflicted"}"#),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["ok"], json!(false));
        assert_eq!(body["error"]["code"], json!("merge_conflict"));
        assert_eq!(body["report"]["merged"], json!(false));
        assert_eq!(body["report"]["conflicts"][0]["symbol_id"], json!("sym_x"));

        for bad in [
            r#"{"tracking_ref":"main"}"#,
            r#"{"bogus":1}"#,
            r#"{"remote":"--upload-pack=x"}"#,
            "not json",
        ] {
            let (status, body) = send(&app, "POST", url, Some("committer-tok"), Some(bad)).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}: {body}");
        }
        assert_eq!(fake.pulls().len(), 3);
    }

    /// `git -C dir <args>` with a fixed identity; panics with stderr on failure.
    fn git_in(dir: &std::path::Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args([
                "-c",
                "user.name=sace-test",
                "-c",
                "user.email=sace-test@example.invalid",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .env("GIT_TERMINAL_PROMPT", "0")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?} in {}: {}",
            dir.display(),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    const LEAN_A: &str = "theorem pulled : True := trivial -- commit A\n";
    const LEAN_B: &str = "theorem pulled : True := trivial -- commit B\n";

    /// Server `repo_root` (`mirror`) of a bare `origin`, plus the teammate checkout `seed` that
    /// pushes to it.
    struct MirrorFixture {
        seed: std::path::PathBuf,
        mirror: std::path::PathBuf,
        sha_a: String,
        store: MemoryStore,
        adapter: sace_adapter_md::MarkdownAdapter,
    }

    impl MirrorFixture {
        /// Commit A (adapted `README.md` + unadapted `proofs/pulled.lean`) cloned into
        /// `mirror` and imported into a `MemoryStore` with `main` and `origin-main` at A and
        /// the Git cursor recorded, as `sace-server repo add --import` leaves it.
        fn new(tag: &str) -> Self {
            use sace_engine::LanguageAdapter as _;
            let root = std::env::temp_dir().join(format!(
                "sace-server-pull-worktree-{tag}-{}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&root);
            let seed = root.join("seed");
            let origin = root.join("origin.git");
            let mirror = root.join("mirror");
            std::fs::create_dir_all(seed.join("proofs")).unwrap();
            git_in(&seed, &["init", "--quiet", "--initial-branch=main"]);
            std::fs::write(seed.join("README.md"), "# Notes\n\nAlpha.\n").unwrap();
            std::fs::write(seed.join("proofs/pulled.lean"), LEAN_A).unwrap();
            git_in(&seed, &["add", "-A"]);
            git_in(&seed, &["commit", "--quiet", "-m", "A"]);
            let (seed_s, origin_s, mirror_s) = (
                seed.to_str().unwrap(),
                origin.to_str().unwrap(),
                mirror.to_str().unwrap(),
            );
            git_in(&root, &["clone", "--quiet", "--bare", seed_s, origin_s]);
            git_in(&seed, &["remote", "add", "origin", origin_s]);
            git_in(&root, &["clone", "--quiet", origin_s, mirror_s]);
            let sha_a = git_in(&mirror, &["rev-parse", "HEAD"]);

            let adapter = <sace_adapter_md::MarkdownAdapter as Default>::default();
            let mut store = MemoryStore::default();
            let snapshot = adapter.import_repo(mirror_s).unwrap();
            let snapshot_id = store.put_snapshot(snapshot).unwrap();
            let commit_a = ObjectStore::put_commit(
                &mut store,
                Commit::new(Vec::new(), snapshot_id, "seed", 1, BTreeSet::new()),
            )
            .unwrap();
            store.cas_ref("main", None, commit_a.clone()).unwrap();
            store
                .cas_ref("origin-main", None, commit_a.clone())
                .unwrap();
            store.record_git_sha(&sha_a, &commit_a).unwrap();
            store
                .record_git_ref_cursor("origin-main", &sha_a, &commit_a)
                .unwrap();
            Self {
                seed,
                mirror,
                sha_a,
                store,
                adapter,
            }
        }

        /// A teammate pushes commit B editing BOTH the adapted `README.md` and the unadapted
        /// `proofs/pulled.lean`; returns B's SHA.
        fn teammate_pushes_b(&self) -> String {
            std::fs::write(self.seed.join("README.md"), "# Notes\n\nBeta.\n").unwrap();
            std::fs::write(self.seed.join("proofs/pulled.lean"), LEAN_B).unwrap();
            git_in(&self.seed, &["commit", "--quiet", "-am", "B"]);
            git_in(&self.seed, &["push", "--quiet", "origin", "main"]);
            git_in(&self.seed, &["rev-parse", "HEAD"])
        }

        fn mirror_head(&self) -> String {
            git_in(&self.mirror, &["rev-parse", "HEAD"])
        }

        fn mirror_lean(&self) -> String {
            std::fs::read_to_string(self.mirror.join("proofs/pulled.lean")).unwrap()
        }

        fn pull(&mut self) -> sace_git::PullReport {
            let opts = sace_git::PullOptions {
                agent: "puller",
                ..sace_git::PullOptions::default()
            };
            pull_into_repo_root(&mut self.store, &self.adapter, &self.mirror, &opts).unwrap()
        }
    }

    #[test]
    fn pull_fast_forwards_a_stale_repo_root_so_unadapted_files_match_the_pulled_commit() {
        let mut fx = MirrorFixture::new("ff");
        let sha_b = fx.teammate_pushes_b();

        // #95: the bare Git bridge lands B in SACE but leaves repo_root's files at A.
        let opts = sace_git::PullOptions {
            agent: "puller",
            ..sace_git::PullOptions::default()
        };
        let bare = sace_git::pull_from_git(&mut fx.store, &fx.adapter, &fx.mirror, &opts).unwrap();
        assert!(bare.merged, "{bare:?}");
        assert_eq!(bare.sync.git_to, sha_b);
        assert_eq!(bare.worktree, None);
        assert_eq!(fx.mirror_head(), fx.sha_a);
        assert_eq!(
            fx.mirror_lean(),
            LEAN_A,
            "stale unadapted file before the fix"
        );

        // The server's pull heals the already-stale checkout even though SACE is up to date.
        let healed = fx.pull();
        assert!(healed.merged, "{healed:?}");
        assert_eq!(
            healed.worktree,
            Some(sace_git::WorktreeSync::Advanced {
                from: fx.sha_a.clone(),
                to: sha_b.clone(),
            })
        );
        assert_eq!(fx.mirror_head(), sha_b);
        assert_eq!(fx.mirror_lean(), LEAN_B);
        assert_eq!(
            std::fs::read_to_string(fx.mirror.join("README.md")).unwrap(),
            "# Notes\n\nBeta.\n"
        );
        let report = serde_json::to_value(&healed).unwrap();
        assert_eq!(report["worktree"]["status"], json!("advanced"));

        let again = fx.pull();
        assert_eq!(
            again.worktree,
            Some(sace_git::WorktreeSync::UpToDate { head: sha_b })
        );
    }

    #[test]
    fn pull_advances_a_clean_repo_root_in_the_same_call() {
        let mut fx = MirrorFixture::new("same-call");
        let sha_b = fx.teammate_pushes_b();
        let report = fx.pull();
        assert!(report.merged, "{report:?}");
        assert!(
            matches!(
                report.worktree,
                Some(sace_git::WorktreeSync::Advanced { .. })
            ),
            "{report:?}"
        );
        assert_eq!(fx.mirror_head(), sha_b);
        assert_eq!(fx.mirror_lean(), LEAN_B);
    }

    #[test]
    fn pull_never_clobbers_uncommitted_edits_in_repo_root() {
        let mut fx = MirrorFixture::new("dirty");
        let sha_b = fx.teammate_pushes_b();
        let human = "theorem wip : True := trivial -- uncommitted human edit\n";
        std::fs::write(fx.mirror.join("proofs/pulled.lean"), human).unwrap();

        let report = fx.pull();
        assert!(report.merged, "the SACE pull still lands: {report:?}");
        assert_eq!(report.sync.git_to, sha_b);
        assert!(
            matches!(
                report.worktree,
                Some(sace_git::WorktreeSync::Skipped { .. })
            ),
            "{report:?}"
        );
        assert_eq!(fx.mirror_head(), fx.sha_a);
        assert_eq!(fx.mirror_lean(), human);
    }
}
