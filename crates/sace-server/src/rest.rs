//! REST API endpoints and health/readiness probes.
//!
//! Every non-2xx response uses the envelope `{ "ok": false, "error": { "code", "message" } }`.
//! Handlers are generic over [`RestBackend`] so they are unit-tested against a fake backend.

use crate::AppState;
use crate::auth::{AgentClaims, Role};
use crate::registry::{RegistryError, RepoEntry, RepoHandle};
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

async fn healthz() -> Json<Value> {
    Json(json!({ "ok": true, "service": "sace-server" }))
}

/// Mount REST routes and `/healthz` + `/readyz`.
pub fn routes() -> Router<AppState> {
    router::<AppState>()
}

/// Structured REST failure rendered as `{ "ok": false, "error": { "code", "message" } }`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestError {
    pub status: StatusCode,
    pub code: &'static str,
    pub message: String,
}

impl RestError {
    pub fn new(status: StatusCode, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            code,
            message: message.into(),
        }
    }

    pub fn bad_request(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, "bad_request", message)
    }

    pub fn unauthorized(message: impl Into<String>) -> Self {
        Self::new(StatusCode::UNAUTHORIZED, "unauthorized", message)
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
        let body = json!({
            "ok": false,
            "error": { "code": self.code, "message": self.message },
        });
        let mut response = (self.status, Json(body)).into_response();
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
}

/// `POST /v1/repos` body.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RegisterRepoRequest {
    pub repo_id: String,
    pub db_path: Option<PathBuf>,
    pub repo_root: Option<PathBuf>,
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
fn authorize<B: RestBackend>(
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

/// `[A-Za-z0-9._-]{1,128}`, not starting with `.` (safe as a directory name).
fn validate_repo_id(repo_id: &str) -> Result<(), RestError> {
    let well_formed = !repo_id.is_empty()
        && repo_id.len() <= MAX_REPO_ID_LEN
        && !repo_id.starts_with('.')
        && repo_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
    if well_formed {
        Ok(())
    } else {
        Err(RestError::bad_request(
            "repo_id must match [A-Za-z0-9._-]{1,128} and not start with `.`",
        ))
    }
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

async fn register_repo<B: RestBackend>(
    State(backend): State<B>,
    headers: HeaderMap,
    body: Bytes,
) -> RestResult {
    let claims = authorize(&backend, &headers, Role::Admin, None)?;
    let request: RegisterRepoRequest = serde_json::from_slice(&body)
        .map_err(|e| RestError::bad_request(format!("invalid JSON body: {e}")))?;
    validate_repo_id(&request.repo_id)?;
    if !can_access(&claims, &request.repo_id) {
        return Err(RestError::forbidden(format!(
            "token is not allowed to access repo `{}`",
            request.repo_id
        )));
    }
    let repo = blocking(backend, move |b| b.register_repo(&request)).await?;
    Ok(ok_json(
        StatusCode::CREATED,
        json!({ "ok": true, "repo": repo }),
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

async fn commits<B: RestBackend>(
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

/// REST routes over any [`RestBackend`] (tests mount it on a fake backend).
pub fn router<B: RestBackend>() -> Router<B> {
    Router::new()
        .route("/healthz", get(healthz))
        .route("/readyz", get(readyz::<B>))
        .route("/v1/repos", get(list_repos::<B>).post(register_repo::<B>))
        .route("/v1/repos/{repo}/head", get(head::<B>))
        .route("/v1/repos/{repo}/search", get(search::<B>))
        .route("/v1/repos/{repo}/grep", get(grep::<B>))
        .route("/v1/repos/{repo}/callers/{symbol_id}", get(callers::<B>))
        .route("/v1/repos/{repo}/graph_health", get(graph_health::<B>))
        .route("/v1/repos/{repo}/unresolved", get(list_unresolved::<B>))
        .route("/v1/repos/{repo}/commits", get(commits::<B>))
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
        let entry = self
            .registry
            .new_entry(&request.repo_id, request.repo_root.clone(), Vec::new())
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
        let reply = crate::mcp_http::McpBackend::handle_jsonrpc(handle.as_ref(), &session, &msg)
            .ok_or_else(|| RestError::internal(format!("`{tool}` produced no reply")))?;
        if let Some(error) = reply.get("error") {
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
        repo_id: entry.repo_id,
        db_path: entry.db_path.display().to_string(),
        repo_root: entry.repo_root.map(|p| p.display().to_string()),
    }
}

fn registry_error(err: &RegistryError) -> RestError {
    let message = err.to_string();
    match err {
        RegistryError::InvalidRepoId(_) | RegistryError::DbPathMismatch { .. } => {
            RestError::bad_request(message)
        }
        RegistryError::NotFound(_) => RestError::not_found(message),
        RegistryError::AlreadyRegistered(_) | RegistryError::Busy(_) => {
            RestError::conflict(message)
        }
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
        .handle_jsonrpc(&format!("rest:{}", claims.agent_id), &msg)
        .ok_or_else(|| RestError::internal(format!("`{tool}` produced no reply")))?;
    if let Some(error) = reply.get("error") {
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
    }

    fn claims(agent_id: &str, role: Role, repos: &[&str]) -> AgentClaims {
        AgentClaims {
            agent_id: agent_id.to_string(),
            role,
            repos: repos.iter().map(ToString::to_string).collect(),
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
            Some(r#"{"repo_id":"gamma","repo_root":"/src/gamma"}"#),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        assert_eq!(body["repo"]["repo_id"], json!("gamma"));
        assert_eq!(body["repo"]["repo_root"], json!("/src/gamma"));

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
