//! Blocking, in-process driver of the server's HTTP router (no socket, no TLS): every request
//! goes through the real middleware, `Mcp-Session-Id` / `Idempotency-Key` headers and status
//! mapping, on a private Tokio runtime. Used by the deterministic simulations in `sace-sim`
//! (which drop and re-open a whole server on the same data dir to model crash + restart) and
//! usable for embedding.

use crate::mcp_http::{IDEMPOTENCY_HEADER, SESSION_HEADER, tool_response};
use axum::Router;
use axum::body::Body;
use axum::http::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE};
use axum::http::{Method, Request};
use http_body_util::BodyExt as _;
use serde_json::Value;
use tower::ServiceExt as _;

/// One HTTP reply of the MCP endpoint.
#[derive(Debug, Clone, PartialEq)]
pub struct McpReply {
    pub status: u16,
    /// The `Mcp-Session-Id` response header, if any.
    pub session_id: Option<String>,
    /// The JSON body (`Value::Null` when empty, e.g. `202` / `204`).
    pub body: Value,
}

impl McpReply {
    /// The `ToolResponse` (`{ok, warnings, result}`) inside a `tools/call` reply.
    pub fn tool(&self) -> Option<Value> {
        tool_response(&self.body)
    }

    /// `true` when this is a `tools/call` reply whose `ToolResponse` has `ok: true`.
    pub fn tool_ok(&self) -> bool {
        self.tool()
            .and_then(|t| t.get("ok").and_then(Value::as_bool))
            .unwrap_or(false)
    }
}

/// Drives an HTTP [`Router`] (e.g. [`crate::build_router`]) in-process on its own runtime.
pub struct InProcessMcp {
    runtime: tokio::runtime::Runtime,
    router: Router,
}

impl std::fmt::Debug for InProcessMcp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InProcessMcp").finish_non_exhaustive()
    }
}

impl InProcessMcp {
    /// Serve `router` on a private multi-threaded runtime (the MCP backend runs on its blocking
    /// pool and the two-phase committer on its workers, exactly as in `serve`).
    pub fn new(router: Router) -> std::io::Result<Self> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .max_blocking_threads(32)
            .enable_all()
            .build()?;
        Ok(Self { runtime, router })
    }

    /// `POST /v1/repos/{repo_id}/mcp` with `body` (one JSON-RPC message or a batch).
    pub fn post(
        &self,
        repo_id: &str,
        bearer: &str,
        session_id: Option<&str>,
        idempotency_key: Option<&str>,
        body: &Value,
    ) -> Result<McpReply, String> {
        self.send(
            Method::POST,
            repo_id,
            bearer,
            session_id,
            idempotency_key,
            Some(body),
        )
    }

    /// `DELETE /v1/repos/{repo_id}/mcp`: terminate `session_id`.
    pub fn delete(
        &self,
        repo_id: &str,
        bearer: &str,
        session_id: &str,
    ) -> Result<McpReply, String> {
        self.send(
            Method::DELETE,
            repo_id,
            bearer,
            Some(session_id),
            None,
            None,
        )
    }

    fn send(
        &self,
        method: Method,
        repo_id: &str,
        bearer: &str,
        session_id: Option<&str>,
        idempotency_key: Option<&str>,
        body: Option<&Value>,
    ) -> Result<McpReply, String> {
        let mut request = Request::builder()
            .method(method)
            .uri(format!("/v1/repos/{repo_id}/mcp"))
            .header(CONTENT_TYPE, "application/json")
            .header(ACCEPT, "application/json")
            .header(AUTHORIZATION, format!("Bearer {bearer}"));
        if let Some(session_id) = session_id {
            request = request.header(SESSION_HEADER, session_id);
        }
        if let Some(key) = idempotency_key {
            request = request.header(IDEMPOTENCY_HEADER, key);
        }
        let request = request
            .body(body.map_or_else(Body::empty, |b| Body::from(b.to_string())))
            .map_err(|e| e.to_string())?;
        let router = self.router.clone();
        self.runtime.block_on(async move {
            let response = router.oneshot(request).await.map_err(|e| e.to_string())?;
            let status = response.status().as_u16();
            let session_id = response
                .headers()
                .get(SESSION_HEADER)
                .and_then(|v| v.to_str().ok())
                .map(ToString::to_string);
            let bytes = response
                .into_body()
                .collect()
                .await
                .map_err(|e| e.to_string())?
                .to_bytes();
            let body = if bytes.is_empty() {
                Value::Null
            } else {
                serde_json::from_slice(&bytes)
                    .map_err(|e| format!("non-JSON reply (HTTP {status}): {e}"))?
            };
            Ok(McpReply {
                status,
                session_id,
                body,
            })
        })
    }
}
