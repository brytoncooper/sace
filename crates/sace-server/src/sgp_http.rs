//! Direct HTTP SGP transport (`POST /v1/sgp` and `POST /v1/repos/{repo}/sgp`).
//!
//! Accepts SGP pipeline JSON directly over HTTP with `Authorization: Bearer <token>`, optional
//! `Idempotency-Key` (exact-once replay, crash-durable when backed by `SQLite`), optional
//! `X-Sace-Session` / `session_id` (for persistent `@sN` handle tables and `tx_id` ownership
//! scoped to `(repo_id, agent_id, session_id)`), and returns clean JSON with structured
//! error/backpressure payloads (`retry_after_ms`, `pressure_level`, `tx_alive`).
//!
//! Zero MCP JSON-RPC 2.0, zero `initialize` handshake, zero `tools/list`, zero `Mcp-Session-Id`,
//! zero SSE `text/event-stream` ceremony.

use crate::AppState;
use crate::auth::{AgentClaims, Role};
use crate::events::RepoEvent;
use crate::http_client::{
    IDEMPOTENCY_KEY_HEADER, SGP_CLIENT_HEADER, SGP_SERVER_VERSION_HEADER, SGP_SESSION_HEADER,
};
use crate::request_log::{self, RequestLog, RestErrorCode, log_wait};
use crate::telemetry::{MetricEvent, TelemetryLogger};
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::header::{AUTHORIZATION, RETRY_AFTER, WWW_AUTHENTICATE};
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json, Router, routing::post};
use sace_mcp::tool_registry::{ToolDescriptor, ToolRole};
use sace_model::sha256_hex;
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

const MAX_SESSIONS: usize = 4_096;
const MAX_IDEMPOTENCY_ENTRIES: usize = 4_096;
const MAX_IDEMPOTENCY_KEY_LEN: usize = 256;
const MAX_SESSION_KEY_LEN: usize = 128;
const MAX_TX_OWNERS: usize = 8_192;
const DEFAULT_SESSION_KEY: &str = "default";

/// Role needed to run internal SGP step `tool`.
#[must_use]
pub fn required_role(tool: &str) -> Role {
    match ToolDescriptor::of(tool).required_role {
        ToolRole::Read => Role::Read,
        ToolRole::Commit => Role::Commit,
        ToolRole::Admin => Role::Admin,
    }
}

/// Exactly-once retry header for SGP requests.
pub const IDEMPOTENCY_HEADER: &str = "idempotency-key";

/// Generation of SACE's direct SGP wire contract.
pub const SACE_PROTOCOL_VERSION: u64 = 1;

/// Transport/backend error codes used across SGP HTTP, REST, and scheduler admission.
pub mod rpc_code {
    pub const PARSE_ERROR: i64 = -32700;
    pub const INVALID_REQUEST: i64 = -32600;
    pub const METHOD_NOT_FOUND: i64 = -32601;
    pub const INVALID_PARAMS: i64 = -32602;
    pub const INTERNAL_ERROR: i64 = -32603;
    pub const UNAUTHORIZED: i64 = -32001;
    pub const SESSION_NOT_FOUND: i64 = -32002;
    pub const FORBIDDEN: i64 = -32003;
    pub const REPO_NOT_FOUND: i64 = -32004;
    pub const IDEMPOTENCY_CONFLICT: i64 = -32009;
    /// The tx's durable lease expired (or was reaped / aborted): HTTP `410 Gone`.
    pub const LEASE_EXPIRED: i64 = -32010;
    /// The tx is mid-commit; retry once that commit finishes: HTTP `409 Conflict`.
    pub const TX_BUSY: i64 = -32011;
    /// The repo's compiler pool queue is full: HTTP `429` + `Retry-After`.
    pub const OVERLOADED: i64 = -32029;
    /// The authenticated caller or repository policy forbids the write.
    pub const POLICY_DENIED: i64 = -32030;
}

/// Internal structured error envelope produced by backend guards and scheduler admission.
pub(crate) fn rpc_error(id: Value, code: i64, message: impl Into<String>) -> Value {
    let mut msg = Map::new();
    msg.insert("jsonrpc".to_string(), Value::from("2.0"));
    msg.insert("id".to_string(), id);
    msg.insert(
        "error".to_string(),
        json!({ "code": code, "message": message.into() }),
    );
    Value::Object(msg)
}

/// Extract the `ToolResponse` (`{ok, warnings, result}`) from a backend tool reply.
pub(crate) fn tool_response(reply: &Value) -> Option<Value> {
    let text = reply
        .get("result")?
        .get("content")?
        .get(0)?
        .get("text")?
        .as_str()?;
    serde_json::from_str(text).ok()
}

/// Lifecycle state of a durable transaction binding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TxBindingState {
    /// Open or committing (caller may still use or retry it).
    Open,
    /// Committed or explicitly aborted.
    Closed,
    /// Lease expired / reaped: caller receives HTTP `410 Gone`.
    Expired,
}

/// Durable `(agent, session)` binding of transaction `tx_id`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TxBinding {
    pub agent_id: String,
    pub session_id: String,
    pub ref_name: String,
    pub state: TxBindingState,
}

/// Outcome of claiming an `Idempotency-Key` for a new request.
#[derive(Debug)]
pub enum IdempotencyClaim {
    /// First use: execute, then record the reply.
    Fresh,
    /// Already executed with the same request: replay this reply.
    Replay(Value),
    /// The same key is executing right now (or crashed mid-flight).
    InFlight,
    /// The key was used for a different request.
    Mismatch,
    /// The durable log could not be read or written (the request is not executed).
    Unavailable(String),
}

/// A crash-durable `Idempotency-Key` log: a recorded reply survives a server restart, so a
/// retried `commit` is answered from it instead of executing twice.
pub trait IdempotencyLog: Send + Sync {
    /// Claim `key` of `agent_id` for a request with `fingerprint`.
    fn claim(&self, agent_id: &str, key: &str, fingerprint: &str) -> IdempotencyClaim;
    /// Record the final reply of a claimed key.
    fn finish(&self, agent_id: &str, key: &str, fingerprint: &str, reply: &Value);
    /// Drop a claim whose request produced no reply (so a retry executes).
    fn abandon(&self, agent_id: &str, key: &str, fingerprint: &str);
}

/// Executes SGP steps and canonical repository operations against ONE repository, e.g. a
/// registry `RepoHandle` wrapping its `McpServer`, `ObjectStore`, and adapter.
pub trait SgpBackend: Send + Sync {
    /// Handle one operation request for warning-cursor session `session_key`.
    fn handle_jsonrpc(&self, session_key: &str, msg: &Value) -> Option<Value>;

    /// Dispatch with caller identity and grants supplied by the authenticated transport.
    fn handle_authenticated_jsonrpc(
        &self,
        session_key: &str,
        msg: &Value,
        _claims: &AgentClaims,
    ) -> Option<Value> {
        self.handle_jsonrpc(session_key, msg)
    }

    /// Durable `(agent, session)` binding of tx `tx_id`, consulted when the transport's RAM
    /// ownership cache misses (e.g. after a restart).
    fn tx_binding(&self, _tx_id: u64) -> Option<TxBinding> {
        None
    }

    /// Open txs durably bound to `session_id`.
    fn session_txs(&self, _session_id: &str) -> Vec<u64> {
        Vec::new()
    }

    /// The backend's crash-durable `Idempotency-Key` log.
    fn idempotency_log(&self) -> Option<&dyn IdempotencyLog> {
        None
    }

    /// Hosted dispatch may retain an owned backend for an admitted deferred test.
    fn handle_hosted_jsonrpc(
        self: Arc<Self>,
        session_key: &str,
        msg: &Value,
        claims: &AgentClaims,
    ) -> Option<Value> {
        self.handle_authenticated_jsonrpc(session_key, msg, claims)
    }
}

/// Activity of one verified SGP session, handed to [`SgpEnv::record_sgp_session`] for live-agent
/// display. Carries only the non-secret [`crate::session_token::session_tag`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SgpSessionSeen<'a> {
    pub repo_id: &'a str,
    /// Bearer-token identity.
    pub agent_id: &'a str,
    /// 12-hex SHA-256 prefix of the scoped session id.
    pub session_tag: &'a str,
    /// Sanitized `X-Sace-Client` label, when provided.
    pub client_name: Option<&'a str>,
    /// Validated `begin_tx` `agent_id` label naming this session; `None` for an ordinary call.
    pub tx_label: Option<&'a str>,
    pub now_ms: u64,
}

/// Environment needed by the direct SGP HTTP transport.
pub trait SgpEnv: Clone + Send + Sync + 'static {
    /// Claims of a valid, unrevoked Bearer token (`None` = 401).
    fn authenticate(&self, bearer_token: &str) -> Option<AgentClaims>;

    /// The repo's backend (`None` = 404). Called only after the repo ACL check passed.
    fn repo_backend(&self, repo_id: &str) -> Option<Arc<dyn SgpBackend>>;

    /// Same-branch presence for a transaction already authorized by the transport.
    fn active_tx_siblings(&self, _repo_id: &str, _tx_id: u64) -> Vec<Value> {
        Vec::new()
    }

    /// Fan a landed commit out to the repo's event subscribers.
    fn publish_commit(
        &self,
        _repo_id: &str,
        _commit_id: &str,
        _agent_id: &str,
        _changed_symbols: Vec<String>,
    ) -> bool {
        false
    }

    /// Clock for request-duration metrics (default: 0).
    fn now_ms(&self) -> u64 {
        0
    }

    /// Record one executed step/tool (`response` = its `ToolResponse`, if any) for metrics.
    fn record_tool(&self, _tool: &str, _response: Option<&Value>, _elapsed_ms: u64) {}

    /// A verified SGP session made a request (`tx_label: None`) or named itself through
    /// `begin_tx` (`tx_label: Some`): display-only live-agent tracking.
    fn record_sgp_session(&self, _seen: &SgpSessionSeen<'_>) {}

    /// Optional local workflow log for completed SGP calls.
    fn telemetry(&self) -> Option<&TelemetryLogger> {
        None
    }

    /// Default repository id for `POST /v1/sgp` when the caller omits `"repo"` / `?repo=`.
    /// Returns `Some(id)` only when unambiguous (e.g. a single registered repository).
    fn default_repo_id(&self) -> Option<String> {
        None
    }
}

impl SgpEnv for AppState {
    fn authenticate(&self, bearer_token: &str) -> Option<AgentClaims> {
        self.auth.verify_bearer(bearer_token).ok()
    }

    fn repo_backend(&self, repo_id: &str) -> Option<Arc<dyn SgpBackend>> {
        let handle: Arc<dyn SgpBackend> = self.registry.open_or_get(repo_id).ok()?;
        Some(handle)
    }

    fn active_tx_siblings(&self, repo_id: &str, tx_id: u64) -> Vec<Value> {
        self.registry
            .open_or_get(repo_id)
            .map(|handle| handle.active_tx_siblings(tx_id))
            .unwrap_or_default()
    }

    fn publish_commit(
        &self,
        repo_id: &str,
        commit_id: &str,
        agent_id: &str,
        changed_symbols: Vec<String>,
    ) -> bool {
        crate::metrics::ServerMetrics::inc(&self.metrics.commits_total);
        let host = self.status.client_machine(agent_id, repo_id);
        self.events.publish(
            repo_id,
            RepoEvent::commit(commit_id, agent_id, changed_symbols).with_host(host),
        );
        true
    }

    fn now_ms(&self) -> u64 {
        self.clock.now_ms()
    }

    fn record_tool(&self, tool: &str, response: Option<&Value>, elapsed_ms: u64) {
        use crate::metrics::ServerMetrics;
        let Some(response) = response else {
            return;
        };
        let ok = response.get("ok").and_then(Value::as_bool).unwrap_or(false);
        let metrics = &self.metrics;
        if tool == "commit" {
            metrics.commit_duration_ms.observe_ms(elapsed_ms);
            if !ok {
                ServerMetrics::inc(&metrics.commits_failed_total);
                let result = response.get("result");
                let conflict = result
                    .and_then(|r| r.get("conflict"))
                    .and_then(Value::as_bool)
                    .unwrap_or_else(|| {
                        result
                            .and_then(|r| r.get("error"))
                            .and_then(Value::as_str)
                            .is_some_and(|e| e.to_ascii_lowercase().contains("conflict"))
                    });
                if conflict {
                    ServerMetrics::inc(&metrics.conflicts_total);
                }
            }
        } else if required_role(tool) == Role::Read {
            ServerMetrics::inc(&metrics.reads_total);
            metrics.read_duration_ms.observe_ms(elapsed_ms);
        } else if ok && ToolDescriptor::of(tool).is_tx_stage_tool {
            ServerMetrics::inc(&metrics.writes_total);
        }
    }

    fn record_sgp_session(&self, seen: &SgpSessionSeen<'_>) {
        self.status.record_session_client(seen);
    }

    fn telemetry(&self) -> Option<&TelemetryLogger> {
        self.telemetry.as_deref()
    }

    fn default_repo_id(&self) -> Option<String> {
        let repos = self.registry.list();
        (repos.len() == 1).then(|| repos[0].repo_id.clone())
    }
}

#[derive(Debug)]
struct SgpSession {
    repo_id: String,
    agent_id: String,
    branches: BTreeMap<String, bool>,
    sgp_state: Arc<Mutex<sace_mcp::sgp_session::SgpSessionState>>,
}

#[derive(Debug, Clone)]
struct TxOwner {
    agent_id: String,
    session_id: String,
    ref_name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct IdempotencyScope {
    repo_id: String,
    agent_id: String,
    session_id: String,
    key: String,
}

#[derive(Debug, Clone)]
enum IdempotencyEntry {
    InFlight {
        fingerprint: String,
    },
    Finished {
        fingerprint: String,
        status: u16,
        body: Value,
    },
}

#[derive(Debug, Default)]
struct Tables {
    sessions: BTreeMap<String, SgpSession>,
    session_order: VecDeque<String>,
    tx_owners: BTreeMap<(String, u64), TxOwner>,
    idempotency: BTreeMap<IdempotencyScope, IdempotencyEntry>,
    idempotency_order: VecDeque<IdempotencyScope>,
}

/// Shared session, transaction-ownership and idempotency table for `POST /v1/sgp`.
#[derive(Debug, Default)]
pub struct SgpSessionTable {
    tables: Mutex<Tables>,
}

impl SgpSessionTable {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> MutexGuard<'_, Tables> {
        self.tables.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn session_state(
        &self,
        scoped_session_id: &str,
        repo_id: &str,
        agent_id: &str,
    ) -> Arc<Mutex<sace_mcp::sgp_session::SgpSessionState>> {
        let mut t = self.lock();
        if let Some(existing) = t.sessions.get(scoped_session_id)
            && existing.repo_id == repo_id
            && existing.agent_id == agent_id
        {
            return Arc::clone(&existing.sgp_state);
        }
        while t.sessions.len() >= MAX_SESSIONS {
            let Some(oldest) = t.session_order.pop_front() else {
                break;
            };
            t.sessions.remove(&oldest);
        }
        let state = Arc::new(Mutex::new(sace_mcp::sgp_session::SgpSessionState::default()));
        t.sessions.insert(
            scoped_session_id.to_owned(),
            SgpSession {
                repo_id: repo_id.to_owned(),
                agent_id: agent_id.to_owned(),
                branches: BTreeMap::new(),
                sgp_state: Arc::clone(&state),
            },
        );
        t.session_order.push_back(scoped_session_id.to_owned());
        state
    }

    fn record_tx(
        &self,
        repo_id: &str,
        tx_id: u64,
        agent_id: &str,
        session_id: &str,
        ref_name: Option<&str>,
    ) {
        let mut t = self.lock();
        if t.tx_owners.len() >= MAX_TX_OWNERS
            && let Some(first) = t.tx_owners.keys().next().cloned()
        {
            t.tx_owners.remove(&first);
        }
        t.tx_owners.insert(
            (repo_id.to_owned(), tx_id),
            TxOwner {
                agent_id: agent_id.to_owned(),
                session_id: session_id.to_owned(),
                ref_name: ref_name.map(ToOwned::to_owned),
            },
        );
    }

    fn release_tx(&self, repo_id: &str, tx_id: u64) {
        self.lock().tx_owners.remove(&(repo_id.to_owned(), tx_id));
    }

    fn tx_owner(&self, repo_id: &str, tx_id: u64) -> Option<TxOwner> {
        self.lock()
            .tx_owners
            .get(&(repo_id.to_owned(), tx_id))
            .cloned()
    }

    fn claim_idempotent(&self, scope: &IdempotencyScope, fingerprint: &str) -> RamIdempotencyClaim {
        let mut t = self.lock();
        if let Some(entry) = t.idempotency.get(scope) {
            return match entry {
                IdempotencyEntry::InFlight { fingerprint: fp } if fp == fingerprint => {
                    RamIdempotencyClaim::InFlight
                }
                IdempotencyEntry::Finished {
                    fingerprint: fp,
                    status,
                    body,
                } if fp == fingerprint => RamIdempotencyClaim::Replay(*status, body.clone()),
                _ => RamIdempotencyClaim::Conflict,
            };
        }
        while t.idempotency.len() >= MAX_IDEMPOTENCY_ENTRIES {
            let Some(oldest) = t.idempotency_order.pop_front() else {
                break;
            };
            t.idempotency.remove(&oldest);
        }
        t.idempotency.insert(
            scope.clone(),
            IdempotencyEntry::InFlight {
                fingerprint: fingerprint.to_owned(),
            },
        );
        t.idempotency_order.push_back(scope.clone());
        RamIdempotencyClaim::Fresh
    }

    fn finish_idempotent(
        &self,
        scope: &IdempotencyScope,
        fingerprint: &str,
        status: StatusCode,
        body: &Value,
    ) {
        let mut t = self.lock();
        t.idempotency.insert(
            scope.clone(),
            IdempotencyEntry::Finished {
                fingerprint: fingerprint.to_owned(),
                status: status.as_u16(),
                body: body.clone(),
            },
        );
    }

    fn abandon_idempotent(&self, scope: &IdempotencyScope) {
        self.lock().idempotency.remove(scope);
    }
}

enum RamIdempotencyClaim {
    Fresh,
    Replay(u16, Value),
    InFlight,
    Conflict,
}

struct ClaimGuard {
    backend: Arc<dyn SgpBackend>,
    table: Arc<SgpSessionTable>,
    scope: IdempotencyScope,
    fingerprint: String,
    settled: bool,
}

impl ClaimGuard {
    fn new(
        backend: Arc<dyn SgpBackend>,
        table: Arc<SgpSessionTable>,
        scope: IdempotencyScope,
        fingerprint: String,
    ) -> Self {
        Self {
            backend,
            table,
            scope,
            fingerprint,
            settled: false,
        }
    }

    fn finish(mut self, status: StatusCode, body: &Value) {
        self.settled = true;
        if let Some(log) = self.backend.idempotency_log() {
            let stored = json!({ "status": status.as_u16(), "body": body });
            let durable_key = self.scope.durable_key();
            log.finish(
                &self.scope.agent_id,
                &durable_key,
                &self.fingerprint,
                &stored,
            );
        } else {
            self.table
                .finish_idempotent(&self.scope, &self.fingerprint, status, body);
        }
    }

    fn abandon(mut self) {
        self.settled = true;
        release_claim(&self.backend, &self.table, &self.scope, &self.fingerprint);
    }
}

impl Drop for ClaimGuard {
    fn drop(&mut self) {
        if self.settled {
            return;
        }
        self.settled = true;
        let backend = Arc::clone(&self.backend);
        let table = Arc::clone(&self.table);
        let scope = self.scope.clone();
        let fingerprint = self.fingerprint.clone();
        // Off-worker drop (#296): never run synchronous SQLite `log.abandon` (which may
        // sleep on `SQLITE_BUSY`) inline on a Tokio async worker thread.
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            drop(handle.spawn_blocking(move || {
                release_claim(&backend, &table, &scope, &fingerprint);
            }));
        } else {
            release_claim(&backend, &table, &scope, &fingerprint);
        }
    }
}

#[derive(Clone)]
struct SgpCallCtx<E> {
    env: E,
    claims: AgentClaims,
    repo_id: String,
    client_session_key: String,
    scoped_session_id: String,
    session_tag: String,
    client_name: Option<String>,
    backend: Arc<dyn SgpBackend>,
    table: Arc<SgpSessionTable>,
}

enum TxAccess {
    Owned,
    Expired,
    Refused,
}

/// Mount `POST /v1/sgp` and `POST /v1/repos/{repo}/sgp` onto [`AppState`].
pub fn routes() -> Router<AppState> {
    router::<AppState>()
}

/// Generic router for any [`SgpEnv`] (production [`AppState`] or unit-test fakes).
pub fn router<E: SgpEnv>() -> Router<E> {
    router_with_table::<E>(Arc::new(SgpSessionTable::new()))
}

/// Generic router backed by an explicit [`SgpSessionTable`].
pub fn router_with_table<E: SgpEnv>(table: Arc<SgpSessionTable>) -> Router<E> {
    Router::new()
        .route("/v1/sgp", post(post_sgp_root::<E>))
        .route("/v1/repos/{repo}/sgp", post(post_sgp_repo::<E>))
        .layer(Extension(table))
}

async fn post_sgp_root<E: SgpEnv>(
    State(env): State<E>,
    Extension(table): Extension<Arc<SgpSessionTable>>,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> Response {
    handle_sgp(env, table, None, headers, uri, body).await
}

async fn post_sgp_repo<E: SgpEnv>(
    State(env): State<E>,
    Extension(table): Extension<Arc<SgpSessionTable>>,
    Path(repo_id): Path<String>,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> Response {
    handle_sgp(env, table, Some(repo_id), headers, uri, body).await
}

fn sgp_error_response(
    status: StatusCode,
    code: &'static str,
    message: impl Into<String>,
    extra: Option<Map<String, Value>>,
) -> Response {
    let mut err = Map::new();
    err.insert("code".into(), json!(code));
    err.insert("message".into(), json!(message.into()));
    let mut retry_after_secs: Option<u64> = None;
    if let Some(fields) = extra {
        retry_after_secs = fields
            .get("retry_after_secs")
            .and_then(Value::as_u64)
            .or_else(|| {
                fields
                    .get("retry_after_ms")
                    .and_then(Value::as_u64)
                    .map(|ms| ms.div_ceil(1_000).max(1))
            });
        for (k, v) in fields {
            err.entry(k).or_insert(v);
        }
    }
    let body = json!({
        "ok": false,
        "error": Value::Object(err),
    });
    let mut resp = (status, Json(body)).into_response();
    resp.extensions_mut().insert(RestErrorCode(code));
    if status == StatusCode::UNAUTHORIZED {
        resp.headers_mut().insert(
            WWW_AUTHENTICATE,
            HeaderValue::from_static("Bearer realm=\"sace\""),
        );
    }
    if matches!(
        status,
        StatusCode::TOO_MANY_REQUESTS | StatusCode::SERVICE_UNAVAILABLE
    ) && let Some(secs) = retry_after_secs
        && let Ok(val) = HeaderValue::from_str(&secs.to_string())
    {
        resp.headers_mut().insert(RETRY_AFTER, val);
    }
    if let Ok(ver) = HeaderValue::from_str(env!("CARGO_PKG_VERSION")) {
        resp.headers_mut().insert(SGP_SERVER_VERSION_HEADER, ver);
    }
    resp
}

fn bearer_token(headers: &HeaderMap) -> Option<&str> {
    let raw = headers.get(AUTHORIZATION)?.to_str().ok()?;
    let token = raw.strip_prefix("Bearer ")?.trim();
    (!token.is_empty()).then_some(token)
}

fn parse_idempotency_key(headers: &HeaderMap) -> Result<Option<String>, Box<Response>> {
    let Some(raw) = headers.get(IDEMPOTENCY_KEY_HEADER) else {
        return Ok(None);
    };
    match raw.to_str() {
        Ok(key)
            if !key.is_empty()
                && key.len() <= MAX_IDEMPOTENCY_KEY_LEN
                && key.bytes().all(|b| b.is_ascii_graphic()) =>
        {
            Ok(Some(key.to_owned()))
        }
        _ => Err(Box::new(sgp_error_response(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            format!("`Idempotency-Key` must be 1..={MAX_IDEMPOTENCY_KEY_LEN} visible ASCII bytes"),
            None,
        ))),
    }
}

fn parse_session_key(
    headers: &HeaderMap,
    body_session: Option<&str>,
) -> Result<String, Box<Response>> {
    let raw = match headers.get(SGP_SESSION_HEADER) {
        Some(value) => match value.to_str() {
            Ok(s) => Some(s),
            Err(_) => {
                return Err(Box::new(sgp_error_response(
                    StatusCode::BAD_REQUEST,
                    "invalid_request",
                    format!(
                        "`{SGP_SESSION_HEADER}` must be 1..={MAX_SESSION_KEY_LEN} visible ASCII bytes"
                    ),
                    None,
                )));
            }
        },
        None => body_session,
    };
    let Some(key) = raw else {
        return Ok(DEFAULT_SESSION_KEY.to_owned());
    };
    if key.is_empty()
        || key.len() > MAX_SESSION_KEY_LEN
        || !key.bytes().all(|b| b.is_ascii_graphic())
    {
        return Err(Box::new(sgp_error_response(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            format!("session_id must be 1..={MAX_SESSION_KEY_LEN} visible ASCII bytes"),
            None,
        )));
    }
    Ok(key.to_owned())
}

fn query_repo(query: Option<&str>) -> Option<String> {
    query?.split('&').find_map(|pair| {
        let (k, v) = pair.split_once('=')?;
        (k == "repo" && !v.is_empty()).then(|| v.to_owned())
    })
}

async fn authorize<E: SgpEnv>(
    env: &E,
    headers: &HeaderMap,
    repo_id: &str,
) -> Result<(AgentClaims, Arc<dyn SgpBackend>), Box<Response>> {
    let Some(token) = bearer_token(headers) else {
        return Err(Box::new(sgp_error_response(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "missing `Authorization: Bearer <token>`",
            None,
        )));
    };
    let Some(claims) = env.authenticate(token) else {
        return Err(Box::new(sgp_error_response(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "invalid or revoked Bearer token",
            None,
        )));
    };
    if !claims.can_access(repo_id, Role::Read) {
        return Err(Box::new(sgp_error_response(
            StatusCode::FORBIDDEN,
            "forbidden",
            format!(
                "agent `{}` is not allowed on repo `{repo_id}`",
                claims.agent_id
            ),
            None,
        )));
    }
    let backend = {
        let env = env.clone();
        let started = request_log::now();
        let lookup_repo_id = repo_id.to_owned();
        let result = tokio::task::spawn_blocking(move || env.repo_backend(&lookup_repo_id)).await;
        log_wait(repo_id, "repo_open", started);
        result.map_err(|e| {
            Box::new(sgp_error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                format!("repo open task failed: {e}"),
                None,
            ))
        })?
    };
    let Some(backend) = backend else {
        return Err(Box::new(sgp_error_response(
            StatusCode::NOT_FOUND,
            "repo_not_found",
            format!("unknown repo `{repo_id}`"),
            None,
        )));
    };
    Ok((claims, backend))
}

async fn handle_sgp<E: SgpEnv>(
    env: E,
    table: Arc<SgpSessionTable>,
    path_repo: Option<String>,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> Response {
    let started = request_log::now();
    let request_bytes = body.len();
    let mut parsed: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => {
            return sgp_error_response(
                StatusCode::BAD_REQUEST,
                "parse_error",
                format!("invalid JSON body: {e}"),
                None,
            );
        }
    };
    let Some(obj) = parsed.as_object_mut() else {
        return sgp_error_response(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "SGP request body must be a JSON object",
            None,
        );
    };

    let body_repo = match obj.remove("repo") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if !s.is_empty() => Some(s),
        Some(_) => {
            return sgp_error_response(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                "`repo` must be a non-empty string",
                None,
            );
        }
    };
    let body_session = match obj.remove("session_id") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s),
        Some(_) => {
            return sgp_error_response(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                "`session_id` must be a string",
                None,
            );
        }
    };
    let body_client = match obj.remove("client_name") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s),
        Some(_) => {
            return sgp_error_response(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                "`client_name` must be a string",
                None,
            );
        }
    };

    let repo_id = match path_repo {
        Some(repo) => {
            if let Some(ref b) = body_repo
                && b != &repo
            {
                return sgp_error_response(
                    StatusCode::BAD_REQUEST,
                    "invalid_request",
                    "`repo` in request body does not match URL path",
                    None,
                );
            }
            repo
        }
        None => match body_repo
            .or_else(|| query_repo(uri.query()))
            .or_else(|| env.default_repo_id())
        {
            Some(repo) => repo,
            None => {
                return sgp_error_response(
                    StatusCode::BAD_REQUEST,
                    "invalid_request",
                    "specify `repo` in the request body, `?repo=<id>`, or call `POST /v1/repos/{repo}/sgp`",
                    None,
                );
            }
        },
    };

    let (claims, backend) = match authorize(&env, &headers, &repo_id).await {
        Ok(ok) => ok,
        Err(resp) => return *resp,
    };
    let idempotency_key = match parse_idempotency_key(&headers) {
        Ok(key) => key,
        Err(resp) => return *resp,
    };
    let client_session_key = match parse_session_key(&headers, body_session.as_deref()) {
        Ok(key) => key,
        Err(resp) => return *resp,
    };
    let client_name = headers
        .get(SGP_CLIENT_HEADER)
        .and_then(|v| v.to_str().ok())
        .or(body_client.as_deref())
        .and_then(crate::session_token::sanitize_client_name);

    let scoped_session_id = format!("sgp:{repo_id}:{}:{client_session_key}", claims.agent_id);
    let session_tag = crate::session_token::session_tag(&scoped_session_id);

    let ctx = SgpCallCtx {
        env,
        claims,
        repo_id,
        client_session_key,
        scoped_session_id,
        session_tag,
        client_name,
        backend,
        table,
    };
    let mut initial_seen = session_seen(&ctx, None);
    initial_seen.now_ms = ctx.env.now_ms();
    ctx.env.record_sgp_session(&initial_seen);

    let fingerprint = idempotency_fingerprint(&ctx.claims, &body);
    let pipeline = parsed;

    let prep_ctx = ctx.clone();
    let prep_pipeline = pipeline.clone();
    let prep_key = idempotency_key.clone();
    let prep_fp = fingerprint.clone();
    let prepared = tokio::task::spawn_blocking(move || {
        prepare_sgp_request(&prep_ctx, &prep_pipeline, prep_key.as_deref(), &prep_fp)
    })
    .await;

    let claim = match prepared {
        Ok(Ok(claim)) => claim,
        Ok(Err(early)) => {
            log_sgp(&ctx.repo_id, early.status(), false, started);
            return with_sgp_headers(*early, &ctx.client_session_key, ctx.claims.role);
        }
        Err(e) => {
            let resp = sgp_error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                format!("sgp prepare task failed: {e}"),
                None,
            );
            log_sgp(&ctx.repo_id, resp.status(), false, started);
            return with_sgp_headers(resp, &ctx.client_session_key, ctx.claims.role);
        }
    };

    let metric = ctx.env.telemetry().map(|_| {
        let mut event = MetricEvent::start(
            ctx.env.now_ms(),
            &ctx.repo_id,
            &ctx.scoped_session_id,
            &ctx.claims.agent_id,
            &json!({ "name": "sgp", "arguments": pipeline }),
            request_bytes,
        );
        event.client_name.clone_from(&ctx.client_name);
        event.tool_profile = Some("sgp".to_owned());
        event
    });
    let started_ms = ctx.env.now_ms();

    let run_ctx = ctx.clone();
    let outcome = tokio::spawn(async move {
        let exec_ctx = run_ctx.clone();
        let exec_pipeline = pipeline.clone();
        let response =
            tokio::task::spawn_blocking(move || execute_sgp_pipeline(&exec_ctx, &exec_pipeline))
                .await;

        let (status, body_val, retry_after_secs, tool_error, is_transient) = match response {
            Ok(resp) => classify_sgp_response(&run_ctx, &pipeline, &resp),
            Err(e) => {
                let err = json!({
                    "ok": false,
                    "error": {
                        "code": "internal_error",
                        "message": format!("sgp execution task failed: {e}"),
                    }
                });
                (StatusCode::INTERNAL_SERVER_ERROR, err, None, true, true)
            }
        };

        let elapsed_ms = run_ctx.env.now_ms().saturating_sub(started_ms);
        run_ctx.env.record_tool("sgp", Some(&body_val), elapsed_ms);
        if let Some(event) = metric
            && let Some(logger) = run_ctx.env.telemetry()
        {
            record_sgp_telemetry(logger, event, &body_val, run_ctx.env.now_ms());
        }

        if let Some(claim) = claim {
            let settle_body = body_val.clone();
            let _ = tokio::task::spawn_blocking(move || {
                if is_transient {
                    claim.abandon();
                } else {
                    claim.finish(status, &settle_body);
                }
            })
            .await;
        }

        (status, body_val, retry_after_secs, tool_error)
    })
    .await;

    let (status, body_val, retry_after_secs, tool_error) = match outcome {
        Ok(res) => res,
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({
                "ok": false,
                "error": {
                    "code": "internal_error",
                    "message": format!("sgp worker failed: {e}"),
                }
            }),
            None,
            true,
        ),
    };

    log_sgp(&ctx.repo_id, status, tool_error, started);
    let mut resp = (status, Json(body_val)).into_response();
    if matches!(
        status,
        StatusCode::TOO_MANY_REQUESTS | StatusCode::SERVICE_UNAVAILABLE
    ) && let Some(secs) = retry_after_secs
        && let Ok(val) = HeaderValue::from_str(&secs.to_string())
    {
        resp.headers_mut().insert(RETRY_AFTER, val);
    }
    with_sgp_headers(resp, &ctx.client_session_key, ctx.claims.role)
}

fn with_sgp_headers(mut resp: Response, client_session_key: &str, role: Role) -> Response {
    if let Ok(val) = HeaderValue::from_str(client_session_key) {
        resp.headers_mut().insert(SGP_SESSION_HEADER, val);
    }
    let role_str = match role {
        Role::Read => "read",
        Role::Commit => "commit",
        Role::Admin => "admin",
    };
    resp.headers_mut().insert(
        crate::http_client::SGP_ROLE_HEADER,
        HeaderValue::from_static(role_str),
    );
    if let Ok(ver) = HeaderValue::from_str(env!("CARGO_PKG_VERSION")) {
        resp.headers_mut().insert(SGP_SERVER_VERSION_HEADER, ver);
    }
    resp
}

fn log_sgp(repo_id: &str, status: StatusCode, tool_error: bool, started: std::time::Instant) {
    RequestLog {
        transport: "sgp",
        method: "POST",
        tool: Some("sgp"),
        repo: Some(repo_id),
        status,
        error: None,
        rest_error: None,
        tool_error,
    }
    .finish(started);
}

fn record_sgp_telemetry(
    logger: &TelemetryLogger,
    event: MetricEvent,
    response: &Value,
    now_ms: u64,
) {
    logger.record(event.finish(response, Some(response), now_ms));
}

fn session_seen<'a, E>(ctx: &'a SgpCallCtx<E>, tx_label: Option<&'a str>) -> SgpSessionSeen<'a> {
    SgpSessionSeen {
        repo_id: &ctx.repo_id,
        agent_id: &ctx.claims.agent_id,
        session_tag: &ctx.session_tag,
        client_name: ctx.client_name.as_deref(),
        tx_label,
        now_ms: 0,
    }
}

fn prepare_sgp_request<E: SgpEnv>(
    ctx: &SgpCallCtx<E>,
    pipeline: &Value,
    idempotency_key: Option<&str>,
    fingerprint: &str,
) -> Result<Option<ClaimGuard>, Box<Response>> {
    // Reject foreign-session / foreign-agent access to any known tx_id BEFORE consulting
    // the idempotency log (Model 20 invNoCrossSessionAliasing): a sibling session sharing the
    // same Bearer token must never replay or probe another session's recorded commit reply.
    if let Some(tx) = pipeline.pointer("/tx/tx_id")
        && !tx.is_null()
    {
        let Some(tx_id) = tx.as_u64() else {
            return Err(Box::new(sgp_error_response(
                StatusCode::BAD_REQUEST,
                "invalid_params",
                "`tx.tx_id` must be a non-negative integer",
                None,
            )));
        };
        let is_foreign = if let Some(owner) = ctx.table.tx_owner(&ctx.repo_id, tx_id) {
            owner.agent_id != ctx.claims.agent_id || owner.session_id != ctx.scoped_session_id
        } else if let Some(binding) = ctx.backend.tx_binding(tx_id) {
            binding.agent_id != ctx.claims.agent_id || binding.session_id != ctx.scoped_session_id
        } else {
            false
        };
        if is_foreign {
            return Err(Box::new(sgp_error_response(
                StatusCode::FORBIDDEN,
                "forbidden",
                format!(
                    "tx {tx_id} is not an open transaction of this session (agent `{}`)",
                    ctx.claims.agent_id
                ),
                None,
            )));
        }
    }

    let scope = idempotency_key.map(|key| IdempotencyScope {
        repo_id: ctx.repo_id.clone(),
        agent_id: ctx.claims.agent_id.clone(),
        session_id: ctx.scoped_session_id.clone(),
        key: key.to_owned(),
    });
    if let Some(scope) = &scope {
        if let Some(log) = ctx.backend.idempotency_log() {
            let durable_key = scope.durable_key();
            match log.claim(&scope.agent_id, &durable_key, fingerprint) {
                IdempotencyClaim::Fresh => {}
                IdempotencyClaim::Replay(stored) => {
                    return Err(Box::new(replay_stored_response(stored)));
                }
                IdempotencyClaim::InFlight => {
                    return Err(Box::new(sgp_error_response(
                        StatusCode::CONFLICT,
                        "idempotency_in_flight",
                        "a request with this `Idempotency-Key` is still executing",
                        None,
                    )));
                }
                IdempotencyClaim::Mismatch => {
                    return Err(Box::new(sgp_error_response(
                        StatusCode::CONFLICT,
                        "idempotency_conflict",
                        "`Idempotency-Key` was already used for a different request",
                        None,
                    )));
                }
                IdempotencyClaim::Unavailable(err) => {
                    return Err(Box::new(sgp_error_response(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "idempotency_unavailable",
                        format!("idempotency log unavailable: {err}"),
                        None,
                    )));
                }
            }
        } else {
            match ctx.table.claim_idempotent(scope, fingerprint) {
                RamIdempotencyClaim::Fresh => {}
                RamIdempotencyClaim::Replay(status, body) => {
                    let status = StatusCode::from_u16(status).unwrap_or(StatusCode::OK);
                    return Err(Box::new((status, Json(body)).into_response()));
                }
                RamIdempotencyClaim::InFlight => {
                    return Err(Box::new(sgp_error_response(
                        StatusCode::CONFLICT,
                        "idempotency_in_flight",
                        "a request with this `Idempotency-Key` is still executing",
                        None,
                    )));
                }
                RamIdempotencyClaim::Conflict => {
                    return Err(Box::new(sgp_error_response(
                        StatusCode::CONFLICT,
                        "idempotency_conflict",
                        "`Idempotency-Key` was already used for a different request",
                        None,
                    )));
                }
            }
        }
    }

    let claim = scope.map(|scope| {
        ClaimGuard::new(
            Arc::clone(&ctx.backend),
            Arc::clone(&ctx.table),
            scope,
            fingerprint.to_owned(),
        )
    });

    if let Some(tx) = pipeline.pointer("/tx/tx_id")
        && !tx.is_null()
        && let Some(tx_id) = tx.as_u64()
    {
        let refusal = match tx_access(ctx, tx_id) {
            TxAccess::Owned => None,
            TxAccess::Expired => {
                ctx.table.release_tx(&ctx.repo_id, tx_id);
                let mut extra = Map::new();
                extra.insert("tx_id".into(), json!(tx_id));
                extra.insert("tx_alive".into(), json!(false));
                Some(sgp_error_response(
                    StatusCode::GONE,
                    "lease_expired",
                    format!(
                        "tx {tx_id} lease expired: the transaction is gone; start a new transaction"
                    ),
                    Some(extra),
                ))
            }
            TxAccess::Refused => Some(sgp_error_response(
                StatusCode::FORBIDDEN,
                "forbidden",
                format!(
                    "tx {tx_id} is not an open transaction of this session (agent `{}`)",
                    ctx.claims.agent_id
                ),
                None,
            )),
        };
        if let Some(refusal) = refusal {
            if let Some(claim) = claim {
                claim.abandon();
            }
            return Err(Box::new(refusal));
        }
    }

    Ok(claim)
}

fn replay_stored_response(stored: Value) -> Response {
    if let (Some(status), Some(body)) = (
        stored
            .get("status")
            .and_then(Value::as_u64)
            .and_then(|s| u16::try_from(s).ok()),
        stored.get("body"),
    ) {
        let status = StatusCode::from_u16(status).unwrap_or(StatusCode::OK);
        return (status, Json(body.clone())).into_response();
    }
    (StatusCode::OK, Json(stored)).into_response()
}

fn tx_access<E>(ctx: &SgpCallCtx<E>, tx_id: u64) -> TxAccess {
    let agent = ctx.claims.agent_id.as_str();
    let session = ctx.scoped_session_id.as_str();
    if let Some(owner) = ctx.table.tx_owner(&ctx.repo_id, tx_id) {
        return if owner.agent_id == agent && owner.session_id == session {
            TxAccess::Owned
        } else {
            TxAccess::Refused
        };
    }
    match ctx.backend.tx_binding(tx_id) {
        Some(b) if b.agent_id == agent && b.session_id == session => match b.state {
            TxBindingState::Open => {
                ctx.table
                    .record_tx(&ctx.repo_id, tx_id, agent, session, Some(&b.ref_name));
                TxAccess::Owned
            }
            TxBindingState::Expired => TxAccess::Expired,
            TxBindingState::Closed => TxAccess::Refused,
        },
        _ => TxAccess::Refused,
    }
}

fn execute_sgp_pipeline<E: SgpEnv>(
    ctx: &SgpCallCtx<E>,
    pipeline: &Value,
) -> sace_mcp::ToolResponse {
    let requested_ref = pipeline.pointer("/tx/ref").and_then(Value::as_str);
    let tx_id = pipeline.pointer("/tx/tx_id").and_then(Value::as_u64);
    let tx_ref = tx_id
        .and_then(|id| ctx.table.tx_owner(&ctx.repo_id, id))
        .and_then(|owner| owner.ref_name);
    let siblings = tx_id.map_or_else(Vec::new, |id| ctx.env.active_tx_siblings(&ctx.repo_id, id));
    let session_state =
        ctx.table
            .session_state(&ctx.scoped_session_id, &ctx.repo_id, &ctx.claims.agent_id);
    let mut local_state = session_state
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    let mut response = sace_mcp::sgp::run_hosted(pipeline, &mut local_state, |tool, args| {
        run_sgp_step(ctx, tool, &args)
    });
    let ref_name = tx_ref
        .as_deref()
        .or(requested_ref)
        .or_else(|| local_state.active_ref())
        .unwrap_or("main")
        .to_owned();
    {
        let mut guard = session_state.lock().unwrap_or_else(PoisonError::into_inner);
        *guard = local_state;
    }
    if !siblings.is_empty() {
        response.result["active_siblings"] = json!(siblings);
    }
    if response.ok
        && let Some(context) = branch_context(ctx, &ref_name)
    {
        response.result["branch_context"] = context;
    }
    response
}

fn classify_sgp_response<E: SgpEnv>(
    ctx: &SgpCallCtx<E>,
    pipeline: &Value,
    response: &sace_mcp::ToolResponse,
) -> (StatusCode, Value, Option<u64>, bool, bool) {
    let body = serde_json::to_value(response).unwrap_or_else(|e| {
        json!({
            "ok": false,
            "error": { "code": "internal_error", "message": e.to_string() },
        })
    });
    if response.ok {
        return (StatusCode::OK, body, None, false, false);
    }
    let err = response.result.get("error");
    let code = err
        .and_then(|e| e.get("code"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let detail_code = err
        .and_then(|e| e.pointer("/detail/code"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let retry_after_ms = err
        .and_then(|e| e.get("retry_after_ms"))
        .and_then(Value::as_u64);
    if retry_after_ms.is_some()
        || matches!(
            code,
            "budget_full"
                | "pressure_red"
                | "sqlite_busy"
                | "transient_backpressure"
                | "overloaded"
        )
        || matches!(
            detail_code,
            "budget_full"
                | "pressure_red"
                | "sqlite_busy"
                | "transient_backpressure"
                | "overloaded"
        )
    {
        let secs = retry_after_ms.map_or(1, |ms| ms.div_ceil(1_000).max(1));
        return (StatusCode::TOO_MANY_REQUESTS, body, Some(secs), true, true);
    }
    if code == "lease_expired" || detail_code == "lease_expired" {
        if let Some(tx_id) = pipeline.pointer("/tx/tx_id").and_then(Value::as_u64) {
            ctx.table.release_tx(&ctx.repo_id, tx_id);
        }
        return (StatusCode::GONE, body, None, true, false);
    }
    if code == "tx_busy" || detail_code == "tx_busy" {
        return (StatusCode::CONFLICT, body, None, true, true);
    }
    if matches!(code, "forbidden" | "policy_denied")
        || matches!(detail_code, "forbidden" | "policy_denied")
    {
        return (StatusCode::FORBIDDEN, body, None, true, false);
    }
    (StatusCode::OK, body, None, true, false)
}

fn run_sgp_step<E: SgpEnv>(
    ctx: &SgpCallCtx<E>,
    tool: &str,
    raw_args: &Value,
) -> sace_mcp::ToolResponse {
    let mut args = match raw_args {
        Value::Null => Map::new(),
        Value::Object(map) => map.clone(),
        _ => {
            return step_error(
                "invalid_params",
                "step arguments must be a JSON object",
                None,
            );
        }
    };
    let needed = required_role(tool);
    if ctx.claims.role < needed {
        return step_error(
            "forbidden",
            format!(
                "tool `{tool}` requires role {needed:?}; agent `{}` has {:?}",
                ctx.claims.agent_id, ctx.claims.role
            ),
            None,
        );
    }
    args.remove("display_sub_agent");
    if tool == "begin_tx" {
        if let Some(sub_agent) = args
            .get("agent_id")
            .and_then(Value::as_str)
            .or(ctx.client_name.as_deref())
            && crate::status_ui::StatusRuntime::valid_sub_agent(&ctx.claims.agent_id, sub_agent)
        {
            args.insert("display_sub_agent".to_owned(), Value::from(sub_agent));
        }
        args.insert(
            "agent_id".to_owned(),
            Value::String(ctx.claims.agent_id.clone()),
        );
    }
    if let Some(tx) = args.get("tx_id")
        && !tx.is_null()
    {
        match tx.as_u64() {
            None => {
                return step_error(
                    "invalid_params",
                    "`tx_id` must be a non-negative integer",
                    None,
                );
            }
            Some(tx_id) => match tx_access(ctx, tx_id) {
                TxAccess::Owned => {}
                TxAccess::Expired => {
                    ctx.table.release_tx(&ctx.repo_id, tx_id);
                    return step_error(
                        "lease_expired",
                        format!("tx {tx_id} lease expired: the transaction is gone"),
                        None,
                    );
                }
                TxAccess::Refused => {
                    return step_error(
                        "forbidden",
                        format!(
                            "tx {tx_id} is not an open transaction of this session (agent `{}`)",
                            ctx.claims.agent_id
                        ),
                        None,
                    );
                }
            },
        }
    }

    let msg = json!({
        "jsonrpc": "2.0",
        "id": null,
        "method": "tools/call",
        "params": { "name": tool, "arguments": Value::Object(args.clone()) },
    });
    let started_ms = ctx.env.now_ms();
    let reply =
        Arc::clone(&ctx.backend).handle_hosted_jsonrpc(&ctx.scoped_session_id, &msg, &ctx.claims);
    let elapsed_ms = ctx.env.now_ms().saturating_sub(started_ms);
    let Some(reply) = reply else {
        return step_error(
            "internal_error",
            format!("tool `{tool}` returned no response"),
            None,
        );
    };

    if let Some(resp_val) = tool_response(&reply) {
        ctx.env.record_tool(tool, Some(&resp_val), elapsed_ms);
        after_step(ctx, tool, &args, &resp_val);
        if let Ok(parsed) = serde_json::from_value::<sace_mcp::ToolResponse>(resp_val) {
            return parsed;
        }
    }

    let error = &reply["error"];
    let rpc = error["code"].as_i64();
    if rpc == Some(rpc_code::LEASE_EXPIRED)
        && let Some(tx_id) = args.get("tx_id").and_then(Value::as_u64)
    {
        ctx.table.release_tx(&ctx.repo_id, tx_id);
    }
    let code = match rpc {
        Some(rpc_code::FORBIDDEN) => "forbidden",
        Some(rpc_code::POLICY_DENIED) => "policy_denied",
        Some(rpc_code::LEASE_EXPIRED) => "lease_expired",
        Some(rpc_code::TX_BUSY) => "tx_busy",
        Some(rpc_code::OVERLOADED) => error
            .pointer("/data/reason")
            .and_then(Value::as_str)
            .unwrap_or("overloaded"),
        _ => "backend_error",
    };
    let mut err_obj = Map::new();
    err_obj.insert("code".into(), error["code"].clone());
    err_obj.insert(
        "message".into(),
        Value::String(
            error["message"]
                .as_str()
                .unwrap_or("tool returned an error")
                .to_owned(),
        ),
    );
    if !error["data"].is_null() {
        err_obj.insert("data".into(), error["data"].clone());
    }
    sace_mcp::ToolResponse {
        ok: false,
        warnings: sace_engine::WarningDelivery::default(),
        result: json!({
            "code": code,
            "error": Value::Object(err_obj),
        }),
    }
}

fn step_error(
    code: &'static str,
    message: impl Into<String>,
    data: Option<Value>,
) -> sace_mcp::ToolResponse {
    let mut err_obj = Map::new();
    err_obj.insert("code".into(), json!(code));
    err_obj.insert("message".into(), json!(message.into()));
    if let Some(data) = data {
        err_obj.insert("data".into(), data);
    }
    sace_mcp::ToolResponse {
        ok: false,
        warnings: sace_engine::WarningDelivery::default(),
        result: json!({
            "code": code,
            "error": Value::Object(err_obj),
        }),
    }
}

fn after_step<E: SgpEnv>(
    ctx: &SgpCallCtx<E>,
    tool: &str,
    args: &Map<String, Value>,
    response: &Value,
) {
    if response.get("ok").and_then(Value::as_bool) != Some(true) {
        return;
    }
    let result = response.get("result").unwrap_or(&Value::Null);
    match tool {
        "begin_tx" => {
            if let Some(tx_id) = result.get("tx_id").and_then(Value::as_u64) {
                ctx.table.record_tx(
                    &ctx.repo_id,
                    tx_id,
                    &ctx.claims.agent_id,
                    &ctx.scoped_session_id,
                    Some(args.get("ref").and_then(Value::as_str).unwrap_or("main")),
                );
            }
            if let Some(label) = args.get("display_sub_agent").and_then(Value::as_str) {
                let mut seen = session_seen(ctx, Some(label));
                seen.now_ms = ctx.env.now_ms();
                ctx.env.record_sgp_session(&seen);
            }
        }
        "commit" | "abort" => {
            if let Some(tx_id) = args.get("tx_id").and_then(Value::as_u64) {
                ctx.table.release_tx(&ctx.repo_id, tx_id);
            }
        }
        _ => {}
    }
    if matches!(tool, "commit" | "merge_branches")
        && let Some(commit_id) = result.get("commit_id").and_then(Value::as_str)
    {
        let changed: Vec<String> = result
            .get("written_symbols")
            .and_then(Value::as_array)
            .map(|ids| {
                ids.iter()
                    .filter_map(Value::as_str)
                    .map(ToOwned::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        let _ = ctx
            .env
            .publish_commit(&ctx.repo_id, commit_id, &ctx.claims.agent_id, changed);
    }
}

fn branch_context<E: SgpEnv>(ctx: &SgpCallCtx<E>, ref_name: &str) -> Option<Value> {
    if ctx
        .table
        .lock()
        .sessions
        .get(&ctx.scoped_session_id)?
        .branches
        .get(ref_name)
        == Some(&true)
    {
        return None;
    }
    let read = |tool: &str, arguments: Value| {
        let query = json!({
            "jsonrpc": "2.0", "id": null, "method": "tools/call",
            "params": { "name": tool, "arguments": arguments },
        });
        let reply = ctx.backend.handle_authenticated_jsonrpc(
            &ctx.scoped_session_id,
            &query,
            &ctx.claims,
        )?;
        tool_response(&reply)
    };
    let resolved = read("head", json!({ "ref": ref_name }))?;
    if resolved.pointer("/result/resolved_from")?.as_str()? != "ref" {
        return None;
    }
    let head = resolved.pointer("/result/commit_id")?.as_str()?;
    let history = read("log_commits", json!({ "ref": head, "limit": 3 }));
    let recent: Vec<_> = history
        .as_ref()
        .and_then(|h| h.pointer("/result/commits")?.as_array())
        .into_iter()
        .flatten()
        .take(3)
        .filter_map(|commit| {
            let id = commit["commit_id"].as_str()?;
            let message = commit["message"].as_str().unwrap_or_default();
            let message: String = message
                .lines()
                .next()
                .unwrap_or_default()
                .chars()
                .take(80)
                .collect();
            let mut summary = json!({ "commit_id": id });
            if !message.is_empty() {
                summary["message"] = json!(message);
            }
            Some(summary)
        })
        .collect();

    let siblings = {
        let mut table = ctx.table.lock();
        let session = table.sessions.get_mut(&ctx.scoped_session_id)?;
        let delivered = session.branches.entry(ref_name.to_owned()).or_default();
        if std::mem::replace(delivered, true) {
            return None;
        }
        table
            .sessions
            .iter()
            .filter(|(id, session)| {
                *id != &ctx.scoped_session_id
                    && session.repo_id == ctx.repo_id
                    && session.branches.contains_key(ref_name)
            })
            .count()
    };
    let mut context = json!({ "ref": ref_name, "head_commit": head });
    if !recent.is_empty() {
        context["recent_commits"] = json!(recent);
    }
    if siblings > 0 {
        context["active_sibling_sessions"] = json!(siblings);
    }
    Some(context)
}

impl IdempotencyScope {
    /// Durable `SQLite` idempotency key namespaced by protocol (`sgp`) and session so SGP
    /// retries never collide with REST idempotency keys or sibling sessions sharing the
    /// same Bearer token (Model 20 `invNoCrossSessionAliasing`).
    fn durable_key(&self) -> String {
        format!("sgp\u{1f}{}\u{1f}{}", self.session_id, self.key)
    }
}

/// Canonical idempotency fingerprint binding both the request payload and the caller's
/// authorization claims (`role`, `allow_paths`, `deny_paths`, `allow_protected`) so a
/// lower-privilege token for the same `agent_id` cannot replay a higher-privilege reply
/// before step-level RBAC or path policy checks run (#215).
fn idempotency_fingerprint(claims: &AgentClaims, body: &[u8]) -> String {
    let body_hash = sha256_hex(body);
    let canonical = json!({
        "v": 1,
        "role": claims.role,
        "allow_paths": &claims.allow_paths,
        "deny_paths": &claims.deny_paths,
        "allow_protected": claims.allow_protected,
        "body_sha256": body_hash,
    });
    sha256_hex(canonical.to_string().as_bytes())
}

fn release_claim(
    backend: &Arc<dyn SgpBackend>,
    table: &Arc<SgpSessionTable>,
    scope: &IdempotencyScope,
    fingerprint: &str,
) {
    if let Some(log) = backend.idempotency_log() {
        let durable_key = scope.durable_key();
        log.abandon(&scope.agent_id, &durable_key, fingerprint);
    } else {
        table.abandon_idempotent(scope);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use http_body_util::BodyExt as _;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tower::ServiceExt as _;

    struct FakeBackend {
        calls: AtomicUsize,
        overloaded: bool,
    }

    impl SgpBackend for FakeBackend {
        fn handle_jsonrpc(&self, _session_key: &str, msg: &Value) -> Option<Value> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let tool = msg["params"]["name"].as_str()?;
            if self.overloaded {
                return Some(json!({
                    "jsonrpc": "2.0",
                    "id": null,
                    "error": {
                        "code": rpc_code::OVERLOADED,
                        "message": "memory budget full",
                        "data": {
                            "reason": "budget_full",
                            "retry_after_secs": 2,
                            "retry_after_ms": 2000,
                            "pressure_level": "yellow",
                            "tx_alive": true,
                        }
                    }
                }));
            }
            let result = match tool {
                "head" => json!({
                    "ref": "main",
                    "resolved_from": "ref",
                    "commit_id": "abc123",
                    "snapshot_id": "snap1",
                }),
                "list_branches" => json!({ "branches": ["main"] }),
                "log_commits" => json!({ "commits": [] }),
                _ => json!({ "ok": true }),
            };
            let body = json!({ "ok": true, "result": result });
            Some(json!({
                "jsonrpc": "2.0",
                "id": null,
                "result": {
                    "isError": false,
                    "content": [{ "type": "text", "text": body.to_string() }]
                }
            }))
        }
    }

    #[derive(Clone)]
    struct FakeEnv {
        backend: Arc<FakeBackend>,
        default_repo: Option<String>,
    }

    impl SgpEnv for FakeEnv {
        fn authenticate(&self, bearer: &str) -> Option<AgentClaims> {
            (bearer == "tok-commit").then(|| AgentClaims {
                agent_id: "agent-a".into(),
                role: Role::Commit,
                repos: vec!["*".into()],
                allow_paths: Vec::new(),
                deny_paths: Vec::new(),
                allow_protected: false,
            })
        }

        fn repo_backend(&self, repo_id: &str) -> Option<Arc<dyn SgpBackend>> {
            if repo_id == "demo" {
                let cloned = Arc::clone(&self.backend);
                let backend: Arc<dyn SgpBackend> = cloned;
                Some(backend)
            } else {
                None
            }
        }
        fn default_repo_id(&self) -> Option<String> {
            self.default_repo.clone()
        }
    }

    async fn post_json(
        app: &Router,
        uri: &str,
        token: Option<&str>,
        headers: &[(&str, &str)],
        body: Value,
    ) -> (StatusCode, HeaderMap, Value) {
        let mut builder = Request::builder()
            .method("POST")
            .uri(uri)
            .header("content-type", "application/json");
        if let Some(tok) = token {
            builder = builder.header(AUTHORIZATION, format!("Bearer {tok}"));
        }
        for (k, v) in headers {
            builder = builder.header(*k, *v);
        }
        let req = builder
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let hdrs = resp.headers().clone();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let json: Value = serde_json::from_slice(&bytes).unwrap();
        (status, hdrs, json)
    }

    #[tokio::test]
    async fn direct_post_v1_sgp_and_repo_route_work_without_mcp_handshake() {
        let backend = Arc::new(FakeBackend {
            calls: AtomicUsize::new(0),
            overloaded: false,
        });
        let env = FakeEnv {
            backend: Arc::clone(&backend),
            default_repo: Some("demo".into()),
        };
        let app = router::<FakeEnv>().with_state(env);

        let (status, hdrs, body) = post_json(
            &app,
            "/v1/sgp",
            Some("tok-commit"),
            &[(SGP_SESSION_HEADER, "sess-1")],
            json!({ "steps": [{ "op": "head" }] }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(hdrs.get(SGP_SESSION_HEADER).unwrap(), "sess-1");
        assert!(hdrs.get(SGP_SERVER_VERSION_HEADER).is_some());
        assert_eq!(body["ok"], true);
        assert_eq!(body["result"]["steps"][0]["op"], "head");

        let (status2, _, body2) = post_json(
            &app,
            "/v1/repos/demo/sgp",
            Some("tok-commit"),
            &[],
            json!({ "session_id": "sess-2", "steps": [{ "op": "branch", "action": "list" }] }),
        )
        .await;
        assert_eq!(status2, StatusCode::OK);
        assert_eq!(body2["ok"], true);
        assert_eq!(body2["result"]["steps"][0]["result"]["branches"][0], "main");
    }

    #[tokio::test]
    async fn direct_sgp_enforces_auth_idempotency_and_backpressure_429() {
        let backend = Arc::new(FakeBackend {
            calls: AtomicUsize::new(0),
            overloaded: false,
        });
        let env = FakeEnv {
            backend: Arc::clone(&backend),
            default_repo: Some("demo".into()),
        };
        let app = router::<FakeEnv>().with_state(env);

        let (status, hdrs, body) = post_json(
            &app,
            "/v1/sgp",
            None,
            &[],
            json!({ "steps": [{ "op": "head" }] }),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert!(hdrs.contains_key(WWW_AUTHENTICATE));
        assert_eq!(body["ok"], false);
        assert_eq!(body["error"]["code"], "unauthorized");

        let before = backend.calls.load(Ordering::SeqCst);
        let (s1, _, b1) = post_json(
            &app,
            "/v1/repos/demo/sgp",
            Some("tok-commit"),
            &[(IDEMPOTENCY_KEY_HEADER, "k-1")],
            json!({ "steps": [{ "op": "branch", "action": "list" }] }),
        )
        .await;
        assert_eq!(s1, StatusCode::OK);
        let after_first = backend.calls.load(Ordering::SeqCst);
        assert!(after_first > before);

        let (s2, _, b2) = post_json(
            &app,
            "/v1/repos/demo/sgp",
            Some("tok-commit"),
            &[(IDEMPOTENCY_KEY_HEADER, "k-1")],
            json!({ "steps": [{ "op": "branch", "action": "list" }] }),
        )
        .await;
        assert_eq!(s2, StatusCode::OK);
        assert_eq!(b1, b2);
        assert_eq!(backend.calls.load(Ordering::SeqCst), after_first);

        let (s3, _, b3) = post_json(
            &app,
            "/v1/repos/demo/sgp",
            Some("tok-commit"),
            &[(IDEMPOTENCY_KEY_HEADER, "k-1")],
            json!({ "steps": [{ "op": "head" }] }),
        )
        .await;
        assert_eq!(s3, StatusCode::CONFLICT);
        assert_eq!(b3["error"]["code"], "idempotency_conflict");

        let overloaded = FakeEnv {
            backend: Arc::new(FakeBackend {
                calls: AtomicUsize::new(0),
                overloaded: true,
            }),
            default_repo: Some("demo".into()),
        };
        let app_429 = router::<FakeEnv>().with_state(overloaded);
        let (s429, hdrs429, b429) = post_json(
            &app_429,
            "/v1/sgp",
            Some("tok-commit"),
            &[(IDEMPOTENCY_KEY_HEADER, "k-bp")],
            json!({ "steps": [{ "op": "head" }] }),
        )
        .await;
        assert_eq!(s429, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(hdrs429.get(RETRY_AFTER).unwrap(), "2");
        assert_eq!(b429["ok"], false);
        assert_eq!(b429["result"]["error"]["code"], "budget_full");
        assert_eq!(b429["result"]["error"]["retry_after_ms"], 2000);
    }

    #[derive(Default)]
    struct RecordingLogState {
        entries: BTreeMap<(String, String), (String, Option<Value>)>,
        recorded_keys: Vec<String>,
        finish_threads: Vec<std::thread::ThreadId>,
        abandon_threads: Vec<std::thread::ThreadId>,
    }

    struct RecordingLog {
        state: Mutex<RecordingLogState>,
        abandon_tx: Option<tokio::sync::mpsc::UnboundedSender<(String, std::thread::ThreadId)>>,
    }

    impl RecordingLog {
        fn new() -> Self {
            Self {
                state: Mutex::new(RecordingLogState::default()),
                abandon_tx: None,
            }
        }

        fn with_abandon_notifier(
            tx: tokio::sync::mpsc::UnboundedSender<(String, std::thread::ThreadId)>,
        ) -> Self {
            Self {
                state: Mutex::new(RecordingLogState::default()),
                abandon_tx: Some(tx),
            }
        }
    }

    impl IdempotencyLog for RecordingLog {
        fn claim(&self, agent_id: &str, key: &str, fingerprint: &str) -> IdempotencyClaim {
            let mut g = self.state.lock().unwrap();
            g.recorded_keys.push(key.to_owned());
            let map_key = (agent_id.to_owned(), key.to_owned());
            if let Some((fp, stored)) = g.entries.get(&map_key) {
                if fp != fingerprint {
                    return IdempotencyClaim::Mismatch;
                }
                return match stored {
                    Some(v) => IdempotencyClaim::Replay(v.clone()),
                    None => IdempotencyClaim::InFlight,
                };
            }
            g.entries.insert(map_key, (fingerprint.to_owned(), None));
            IdempotencyClaim::Fresh
        }

        fn finish(&self, agent_id: &str, key: &str, fingerprint: &str, response: &Value) {
            let mut g = self.state.lock().unwrap();
            g.finish_threads.push(std::thread::current().id());
            g.entries.insert(
                (agent_id.to_owned(), key.to_owned()),
                (fingerprint.to_owned(), Some(response.clone())),
            );
        }

        fn abandon(&self, agent_id: &str, key: &str, _fingerprint: &str) {
            let tid = std::thread::current().id();
            {
                let mut g = self.state.lock().unwrap();
                g.abandon_threads.push(tid);
                g.entries.remove(&(agent_id.to_owned(), key.to_owned()));
            }
            if let Some(tx) = &self.abandon_tx {
                let _ = tx.send((key.to_owned(), tid));
            }
        }
    }

    struct DurableBackend {
        calls: AtomicUsize,
        overloaded: bool,
        log: Option<RecordingLog>,
    }

    impl SgpBackend for DurableBackend {
        fn handle_jsonrpc(&self, _session_key: &str, msg: &Value) -> Option<Value> {
            let n = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
            let tool = msg["params"]["name"].as_str()?;
            if self.overloaded {
                return Some(json!({
                    "jsonrpc": "2.0",
                    "id": null,
                    "error": {
                        "code": rpc_code::OVERLOADED,
                        "message": "memory budget full",
                        "data": {
                            "reason": "budget_full",
                            "retry_after_secs": 1,
                            "retry_after_ms": 1000,
                            "pressure_level": "yellow",
                            "tx_alive": true,
                        }
                    }
                }));
            }
            let result = json!({ "tool": tool, "call_seq": n });
            let body = json!({ "ok": true, "result": result });
            Some(json!({
                "jsonrpc": "2.0",
                "id": null,
                "result": {
                    "isError": false,
                    "content": [{ "type": "text", "text": body.to_string() }]
                }
            }))
        }

        fn idempotency_log(&self) -> Option<&dyn IdempotencyLog> {
            self.log.as_ref().map(|l| {
                let log: &dyn IdempotencyLog = l;
                log
            })
        }
    }

    #[derive(Clone)]
    struct MultiClaimsEnv {
        backend: Arc<DurableBackend>,
    }

    impl SgpEnv for MultiClaimsEnv {
        fn authenticate(&self, bearer: &str) -> Option<AgentClaims> {
            let base = |role, allow_paths, deny_paths, allow_protected| AgentClaims {
                agent_id: "agent-a".into(),
                role,
                repos: vec!["*".into()],
                allow_paths,
                deny_paths,
                allow_protected,
            };
            match bearer {
                "tok-admin" => Some(base(Role::Admin, Vec::new(), Vec::new(), true)),
                "tok-read" => Some(base(Role::Read, Vec::new(), Vec::new(), false)),
                "tok-narrow" => Some(base(
                    Role::Admin,
                    vec!["src/public/**".into()],
                    Vec::new(),
                    true,
                )),
                "tok-deny" => Some(base(
                    Role::Admin,
                    Vec::new(),
                    vec!["src/secret/**".into()],
                    true,
                )),
                "tok-unprotected" => Some(base(Role::Admin, Vec::new(), Vec::new(), false)),
                _ => None,
            }
        }

        fn repo_backend(&self, repo_id: &str) -> Option<Arc<dyn SgpBackend>> {
            if repo_id == "demo" {
                let cloned = Arc::clone(&self.backend);
                let backend: Arc<dyn SgpBackend> = cloned;
                Some(backend)
            } else {
                None
            }
        }
    }

    /// Regression test for #215: a lower-privilege or narrower-path token for the same
    /// `agent_id` MUST NOT replay a higher-privilege reply via `Idempotency-Key`.
    #[tokio::test]
    async fn idempotency_replay_rejects_downgraded_role_and_narrowed_paths() {
        for durable in [false, true] {
            let backend = Arc::new(DurableBackend {
                calls: AtomicUsize::new(0),
                overloaded: false,
                log: durable.then(RecordingLog::new),
            });
            let app = router::<MultiClaimsEnv>().with_state(MultiClaimsEnv {
                backend: Arc::clone(&backend),
            });
            let payload = json!({ "steps": [{ "op": "head" }] });
            let hdrs = [
                (SGP_SESSION_HEADER, "sess-priv"),
                (IDEMPOTENCY_KEY_HEADER, "k-priv"),
            ];

            let (s1, _, b1) = post_json(
                &app,
                "/v1/repos/demo/sgp",
                Some("tok-admin"),
                &hdrs,
                payload.clone(),
            )
            .await;
            assert_eq!(s1, StatusCode::OK, "durable={durable}: {b1}");
            let after_first = backend.calls.load(Ordering::SeqCst);
            assert!(after_first > 0);

            // Same claims replay cleanly without re-executing.
            let (s_same, _, b_same) = post_json(
                &app,
                "/v1/repos/demo/sgp",
                Some("tok-admin"),
                &hdrs,
                payload.clone(),
            )
            .await;
            assert_eq!(s_same, StatusCode::OK, "durable={durable}: {b_same}");
            assert_eq!(b1, b_same);
            assert_eq!(backend.calls.load(Ordering::SeqCst), after_first);

            // Any downgrade in role, allow_paths, deny_paths, or allow_protected must be
            // rejected with 409 idempotency_conflict — never replayed.
            for downgraded in ["tok-read", "tok-narrow", "tok-deny", "tok-unprotected"] {
                let (status, _, body) = post_json(
                    &app,
                    "/v1/repos/demo/sgp",
                    Some(downgraded),
                    &hdrs,
                    payload.clone(),
                )
                .await;
                assert_eq!(
                    status,
                    StatusCode::CONFLICT,
                    "durable={durable} token={downgraded} must not replay admin reply: {body}"
                );
                assert_eq!(body["error"]["code"], "idempotency_conflict");
                assert_eq!(backend.calls.load(Ordering::SeqCst), after_first);
            }
        }
    }

    /// Regression test for Model 20 `invNoCrossSessionAliasing`: sibling sessions sharing a
    /// Bearer token and `Idempotency-Key` on single-shot pipelines (no `tx_id`) must not replay
    /// or collide with each other, and durable `SQLite` keys must be namespaced by `sgp\x1f<session>\x1f<key>`.
    #[tokio::test]
    async fn cross_session_idempotency_is_isolated_and_durable_keys_are_namespaced() {
        for durable in [false, true] {
            let backend = Arc::new(DurableBackend {
                calls: AtomicUsize::new(0),
                overloaded: false,
                log: durable.then(RecordingLog::new),
            });
            let app = router::<MultiClaimsEnv>().with_state(MultiClaimsEnv {
                backend: Arc::clone(&backend),
            });

            let body_a = json!({ "steps": [{ "op": "head" }] });
            let (status_first, _, reply_first) = post_json(
                &app,
                "/v1/repos/demo/sgp",
                Some("tok-admin"),
                &[
                    (SGP_SESSION_HEADER, "sess-a"),
                    (IDEMPOTENCY_KEY_HEADER, "k-shared"),
                ],
                body_a.clone(),
            )
            .await;
            assert_eq!(
                status_first,
                StatusCode::OK,
                "durable={durable}: {reply_first}"
            );
            let after_first = backend.calls.load(Ordering::SeqCst);
            assert!(after_first > 0);

            // Session B with same token + same Idempotency-Key (even different body!) executes
            // independently without replaying or colliding with Session A.
            let body_other = json!({ "steps": [{ "op": "branch", "action": "list" }] });
            let (status_other, _, reply_other) = post_json(
                &app,
                "/v1/repos/demo/sgp",
                Some("tok-admin"),
                &[
                    (SGP_SESSION_HEADER, "sess-b"),
                    (IDEMPOTENCY_KEY_HEADER, "k-shared"),
                ],
                body_other,
            )
            .await;
            assert_eq!(
                status_other,
                StatusCode::OK,
                "durable={durable}: {reply_other}"
            );
            let after_other = backend.calls.load(Ordering::SeqCst);
            assert!(after_other > after_first);
            assert_ne!(reply_first, reply_other);

            // Session A retrying its own key still gets an exact replay.
            let (status_replay, _, reply_replay) = post_json(
                &app,
                "/v1/repos/demo/sgp",
                Some("tok-admin"),
                &[
                    (SGP_SESSION_HEADER, "sess-a"),
                    (IDEMPOTENCY_KEY_HEADER, "k-shared"),
                ],
                body_a,
            )
            .await;
            assert_eq!(
                status_replay,
                StatusCode::OK,
                "durable={durable}: {reply_replay}"
            );
            assert_eq!(reply_first, reply_replay);
            assert_eq!(backend.calls.load(Ordering::SeqCst), after_other);

            if let Some(log) = &backend.log {
                let keys = log.state.lock().unwrap().recorded_keys.clone();
                assert_eq!(
                    keys,
                    vec![
                        "sgp\u{1f}sgp:demo:agent-a:sess-a\u{1f}k-shared".to_owned(),
                        "sgp\u{1f}sgp:demo:agent-a:sess-b\u{1f}k-shared".to_owned(),
                        "sgp\u{1f}sgp:demo:agent-a:sess-a\u{1f}k-shared".to_owned(),
                    ]
                );
            }
        }
    }

    /// Regression test for #296: dropping an unsettled `ClaimGuard` on a Tokio async worker
    /// hands `SQLite` `log.abandon` to `spawn_blocking` instead of blocking the worker thread,
    /// and `handle_sgp` settles `log.finish`/`log.abandon` off async workers too.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_unsettled_claim_dropped_on_an_async_worker_is_abandoned_off_it() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let backend_concrete = Arc::new(DurableBackend {
            calls: AtomicUsize::new(0),
            overloaded: false,
            log: Some(RecordingLog::with_abandon_notifier(tx)),
        });
        let backend_cloned = Arc::clone(&backend_concrete);
        let backend: Arc<dyn SgpBackend> = backend_cloned;
        let table = Arc::new(SgpSessionTable::default());
        let scope = IdempotencyScope {
            repo_id: "demo".into(),
            agent_id: "agent-a".into(),
            session_id: "sgp:demo:agent-a:sess-drop".into(),
            key: "k-drop".into(),
        };

        let worker_tid = std::thread::current().id();
        let guard = ClaimGuard::new(backend, table, scope.clone(), "fp-drop".into());
        drop(guard);

        let (abandoned_key, abandon_tid) =
            tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
                .await
                .expect("drop must schedule off-worker abandon")
                .expect("abandon channel open");
        assert_eq!(abandoned_key, scope.durable_key());
        assert_ne!(
            abandon_tid, worker_tid,
            "unsettled ClaimGuard drop must abandon off the Tokio async worker"
        );

        // Also verify `handle_sgp` finishes durable claims off the async worker thread.
        let app = router::<MultiClaimsEnv>().with_state(MultiClaimsEnv {
            backend: Arc::clone(&backend_concrete),
        });
        let (status, _, body) = post_json(
            &app,
            "/v1/repos/demo/sgp",
            Some("tok-admin"),
            &[
                (SGP_SESSION_HEADER, "sess-finish"),
                (IDEMPOTENCY_KEY_HEADER, "k-finish"),
            ],
            json!({ "steps": [{ "op": "head" }] }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let finish_threads = backend_concrete
            .log
            .as_ref()
            .unwrap()
            .state
            .lock()
            .unwrap()
            .finish_threads
            .clone();
        assert_eq!(finish_threads.len(), 1);
        assert_ne!(
            finish_threads[0], worker_tid,
            "handle_sgp must settle durable claims off the Tokio async worker"
        );
    }
}
