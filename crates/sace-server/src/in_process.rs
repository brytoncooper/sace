//! Blocking, in-process driver of the server's HTTP router (no socket, no TLS): every request
//! goes through the real middleware, `X-Sace-Session` / `Idempotency-Key` headers and status
//! mapping, on a private Tokio runtime. Used by the deterministic simulations in `sace-sim`
//! (which drop and re-open a whole server on the same data dir to model crash + restart) and
//! usable for embedding.

use crate::http_client::SGP_SESSION_HEADER;
use crate::sgp_http::IDEMPOTENCY_HEADER;
use axum::Router;
use axum::body::Body;
use axum::http::header::{AUTHORIZATION, CONTENT_TYPE};
use axum::http::{Method, Request};
use http_body_util::BodyExt as _;
use serde_json::Value;
use tower::ServiceExt as _;

/// One HTTP reply of the direct SGP endpoint (`POST /v1/repos/{repo_id}/sgp`).
#[derive(Debug, Clone, PartialEq)]
pub struct SgpReply {
    pub status: u16,
    /// The `X-Sace-Session` response header, if any.
    pub session_id: Option<String>,
    /// The JSON body (`Value::Null` when empty).
    pub body: Value,
}

impl SgpReply {
    /// `true` when the HTTP status is 200 and the SGP envelope reports `"ok": true`.
    #[must_use]
    pub fn ok(&self) -> bool {
        self.status == 200
            && self
                .body
                .get("ok")
                .and_then(Value::as_bool)
                .unwrap_or(false)
    }

    /// The `tx_id` reported by the SGP pipeline envelope (top-level or inside `result`).
    #[must_use]
    pub fn tx_id(&self) -> Option<u64> {
        self.body
            .pointer("/result/tx_id")
            .or_else(|| self.body.get("tx_id"))
            .and_then(Value::as_u64)
    }

    /// Result payload of step `index` (`result.steps[index].result`).
    #[must_use]
    pub fn step(&self, index: usize) -> Option<&Value> {
        self.body.pointer(&format!("/result/steps/{index}/result"))
    }
}

/// Drives an HTTP [`Router`] (e.g. [`crate::build_router`]) in-process on its own runtime.
pub struct InProcessSgp {
    runtime: tokio::runtime::Runtime,
    router: Router,
}

impl std::fmt::Debug for InProcessSgp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InProcessSgp").finish_non_exhaustive()
    }
}

impl InProcessSgp {
    /// Serve `router` on a private multi-threaded runtime (the SGP backend runs on its blocking
    /// pool and the two-phase committer on its workers, exactly as in `serve`).
    pub fn new(router: Router) -> std::io::Result<Self> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .max_blocking_threads(32)
            .enable_all()
            .build()?;
        Ok(Self { runtime, router })
    }

    /// `POST /v1/repos/{repo_id}/sgp` with an SGP pipeline JSON `body`.
    pub fn post(
        &self,
        repo_id: &str,
        bearer: &str,
        session_id: Option<&str>,
        idempotency_key: Option<&str>,
        body: &Value,
    ) -> Result<SgpReply, String> {
        let mut request = Request::builder()
            .method(Method::POST)
            .uri(format!("/v1/repos/{repo_id}/sgp"))
            .header(CONTENT_TYPE, "application/json")
            .header(AUTHORIZATION, format!("Bearer {bearer}"));
        if let Some(session_id) = session_id {
            request = request.header(SGP_SESSION_HEADER, session_id);
        }
        if let Some(key) = idempotency_key {
            request = request.header(IDEMPOTENCY_HEADER, key);
        }
        let request = request
            .body(Body::from(body.to_string()))
            .map_err(|e| e.to_string())?;
        let router = self.router.clone();
        self.runtime.block_on(async move {
            let response = router.oneshot(request).await.map_err(|e| e.to_string())?;
            let status = response.status().as_u16();
            let session_id = response
                .headers()
                .get(SGP_SESSION_HEADER)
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
                    .map_err(|e| format!("invalid JSON response ({status}): {e}"))?
            };
            Ok(SgpReply {
                status,
                session_id,
                body,
            })
        })
    }
}
