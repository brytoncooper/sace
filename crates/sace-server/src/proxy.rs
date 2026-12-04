//! Stdio-to-HTTPS MCP proxy client and VM delta-apply helper.
//!
//! `sace-server proxy` lets any local stdio MCP client (Claude Code, Codex, Cursor, T3 Code, or a
//! remote VM agent) talk to a remote `sace-server` over MCP Streamable HTTP. Each newline-delimited
//! JSON-RPC message read from stdin is `POST`ed with `Authorization: Bearer <token>`; the
//! `Mcp-Session-Id` the server assigns on `initialize` is forwarded on every later request; and
//! every `tools/call` carries a deterministic `Idempotency-Key` that is reused verbatim on each
//! retry, so a call retried after a lost reply or an HTTP 429/502/503 executes exactly once.
//! # Progress
//! A `tools/call` the server answers as a `text/event-stream` (it carried
//! `params._meta.progressToken`, forwarded verbatim) is decoded incrementally: every
//! `notifications/progress` is written to stdout the moment it arrives, so the local client's
//! inactivity timer keeps resetting while the server works; the final reply follows.
//! # Stale-proxy guards
//! [`proxy_lines_with`] fails fast on a server protocol or minor-version mismatch, answers a
//! request that gets neither a reply nor progress within its call deadline (default
//! [`DEFAULT_CALL_TIMEOUT`], longer than the longest `run_tests` run; every progress
//! notification restarts it) with an error instead of hanging, and transparently re-initializes
//! after `SESSION_NOT_FOUND` (issue #138).
//! # Transport
//! The client is hyper's low-level HTTP/1.1 connection API over `tokio-rustls` with the `ring`
//! provider (zero `openssl-sys`). `https://` endpoints are verified against the PEM bundle in
//! [`ProxyConfig::ca_pem`] (this build ships no public root store, so the bundle is required);
//! plain `http://` is accepted for local development.

use crate::delta::{self, DeltaBundle};
use bytes::Bytes;
use futures_util::StreamExt as _;
use futures_util::future::{AbortHandle, Abortable};
use futures_util::stream::FuturesUnordered;
use http::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HOST, RETRY_AFTER};
use http::{HeaderMap, HeaderValue, Method, Request, StatusCode, Uri};
use http_body_util::{BodyExt, Full, Limited};
use hyper_util::rt::TokioIo;
use rustls::pki_types::ServerName;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::sync::{RwLock, mpsc, watch};
use tokio_rustls::TlsConnector;

/// Configuration for `sace-server proxy` and `sace-server apply-delta`.
///
/// `Debug` redacts [`ProxyConfig::bearer_token`] so the config can be logged safely.
#[derive(Clone)]
pub struct ProxyConfig {
    /// MCP endpoint, e.g. `https://host:8443/v1/repos/worth/mcp` (`http://` for local dev).
    pub endpoint_url: String,
    /// Sent as `Authorization: Bearer <token>` on every request.
    pub bearer_token: String,
    /// PEM bundle of trusted CA certificates; required for `https://` endpoints.
    pub ca_pem: Option<PathBuf>,
    /// Retries after the first attempt for transport errors and HTTP 429/502/503.
    pub max_retries: u32,
}

impl fmt::Debug for ProxyConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProxyConfig")
            .field("endpoint_url", &self.endpoint_url)
            .field("bearer_token", &"<redacted>")
            .field("ca_pem", &self.ca_pem)
            .field("max_retries", &self.max_retries)
            .finish()
    }
}

/// Header carrying the MCP Streamable HTTP session id the server assigns on `initialize`.
pub const MCP_SESSION_ID: &str = "mcp-session-id";

/// Header carrying the negotiated MCP protocol version on every request after `initialize`.
pub const MCP_PROTOCOL_VERSION: &str = "mcp-protocol-version";

/// Header carrying the exact-once key of a `tools/call` request.
pub const IDEMPOTENCY_KEY: &str = "idempotency-key";

/// JSON-RPC error code the proxy answers with when the upstream request fails.
pub const UPSTREAM_ERROR_CODE: i64 = -32000;

/// First retry delay; doubles per attempt up to [`BACKOFF_MAX_MS`].
const BACKOFF_BASE_MS: u64 = 25;

/// Upper bound of one exponential backoff delay.
const BACKOFF_MAX_MS: u64 = 2_000;

/// Upper bound honoured for a server-sent `Retry-After` (seconds).
const RETRY_AFTER_MAX_SECS: u64 = 30;

/// Upper bound of one buffered response body (a delta bundle can be large).
const MAX_RESPONSE_BYTES: usize = 256 * 1024 * 1024;

/// Every way the proxy client can fail.
#[derive(Debug, thiserror::Error)]
pub enum ProxyError {
    #[error("invalid url `{url}`: {reason}")]
    InvalidUrl { url: String, reason: String },
    #[error("invalid proxy configuration: {0}")]
    Config(String),
    #[error("tls: {0}")]
    Tls(String),
    /// Connection, handshake or mid-request failure; retried up to `max_retries`.
    #[error("transport: {0}")]
    Transport(String),
    #[error("http {status} from {url}: {body}")]
    Status {
        status: u16,
        url: String,
        body: String,
    },
    #[error("invalid json: {0}")]
    Json(#[from] serde_json::Error),
    #[error("i/o: {0}")]
    Io(#[from] std::io::Error),
    #[error("delta apply: {0}")]
    Delta(String),
}

impl ProxyError {
    /// Whether retrying the same request may succeed.
    pub fn is_transient(&self) -> bool {
        matches!(self, Self::Transport(_))
    }
}

/// A parsed `http://` / `https://` origin plus request target.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Endpoint {
    tls: bool,
    host: String,
    port: u16,
    authority: String,
    path_and_query: String,
}

impl Endpoint {
    fn parse(url: &str) -> Result<Self, ProxyError> {
        let invalid = |reason: String| ProxyError::InvalidUrl {
            url: url.to_string(),
            reason,
        };
        let uri: Uri = url
            .parse()
            .map_err(|e: http::uri::InvalidUri| invalid(e.to_string()))?;
        let tls = match uri.scheme_str() {
            Some("https") => true,
            Some("http") => false,
            _ => return Err(invalid("scheme must be http or https".to_string())),
        };
        let authority = uri
            .authority()
            .ok_or_else(|| invalid("missing host".to_string()))?;
        if authority.as_str().contains('@') {
            return Err(invalid("userinfo is not supported".to_string()));
        }
        let host = authority
            .host()
            .trim_start_matches('[')
            .trim_end_matches(']')
            .to_string();
        if host.is_empty() {
            return Err(invalid("missing host".to_string()));
        }
        let port = authority.port_u16().unwrap_or(if tls { 443 } else { 80 });
        let path_and_query = uri
            .path_and_query()
            .map_or_else(|| "/".to_string(), |p| p.as_str().to_string());
        Ok(Self {
            tls,
            host,
            port,
            authority: authority.as_str().to_string(),
            path_and_query,
        })
    }

    fn url(&self) -> String {
        let scheme = if self.tls { "https" } else { "http" };
        format!("{scheme}://{}{}", self.authority, self.path_and_query)
    }

    /// Resolve `target` (an origin-relative `/path` or an absolute URL) against this endpoint.
    ///
    /// An absolute URL must share this endpoint's origin: the bearer token is never sent to
    /// another host.
    fn resolve(&self, target: &str) -> Result<Self, ProxyError> {
        if target.starts_with('/') {
            let path: http::uri::PathAndQuery =
                target
                    .parse()
                    .map_err(|e: http::uri::InvalidUri| ProxyError::InvalidUrl {
                        url: target.to_string(),
                        reason: e.to_string(),
                    })?;
            return Ok(Self {
                path_and_query: path.as_str().to_string(),
                ..self.clone()
            });
        }
        let resolved = Self::parse(target)?;
        if resolved.tls != self.tls || resolved.host != self.host || resolved.port != self.port {
            return Err(ProxyError::InvalidUrl {
                url: target.to_string(),
                reason: format!(
                    "origin differs from the configured endpoint `{}`; refusing to send the bearer token there",
                    self.url()
                ),
            });
        }
        Ok(resolved)
    }
}

/// One HTTP response: buffered, or (a 2xx `text/event-stream`) decoded as it streamed in.
#[derive(Debug)]
struct HttpResponse {
    status: StatusCode,
    headers: HeaderMap,
    /// The buffered body (empty for a streamed event stream).
    body: Bytes,
    /// Messages of a streamed event stream, minus the notifications handed to the sink.
    streamed: Option<Vec<Value>>,
}

/// Where a streamed reply's JSON-RPC notifications go the moment they arrive.
type NotificationSink = mpsc::UnboundedSender<Value>;

/// MCP Streamable HTTP client used by `sace-server proxy` and `sace-server apply-delta`.
///
/// Every request carries `Authorization: Bearer <token>`. The `Mcp-Session-Id` (and the
/// negotiated protocol version) returned by `initialize` are captured and forwarded on every
/// later request. Each `tools/call` carries a deterministic [`idempotency_key`]. Transport errors
/// and HTTP 429/502/503 are retried with bounded exponential backoff (or the server's
/// `Retry-After`) up to `max_retries` times, resending the exact same body and key; a keyed call
/// also retries `409` (the same key still executing server-side). A non-2xx reply carrying a
/// JSON-RPC error is returned as that reply.
#[derive(Clone)]
pub struct HttpMcpClient {
    endpoint: Endpoint,
    bearer_token: String,
    tls: Option<Arc<rustls::ClientConfig>>,
    max_retries: u32,
    session_id: Option<String>,
    protocol_version: Option<String>,
    /// This machine's short host name, sent as `X-Sace-Host` (display only on the server).
    client_host: Option<&'static str>,
}

/// This machine's sanitized short host name, resolved once per process.
fn client_host() -> Option<&'static str> {
    static HOST: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    HOST.get_or_init(crate::git_clone::local_hostname)
        .as_deref()
}

impl fmt::Debug for HttpMcpClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HttpMcpClient")
            .field("endpoint", &self.endpoint.url())
            .field("bearer_token", &"<redacted>")
            .field("tls", &self.tls.is_some())
            .field("max_retries", &self.max_retries)
            .field("session_id", &self.session_id)
            .field("protocol_version", &self.protocol_version)
            .field("client_host", &self.client_host)
            .finish()
    }
}

impl TryFrom<ProxyConfig> for HttpMcpClient {
    type Error = ProxyError;

    fn try_from(cfg: ProxyConfig) -> Result<Self, ProxyError> {
        let endpoint = Endpoint::parse(&cfg.endpoint_url)?;
        if HeaderValue::from_str(&format!("Bearer {}", cfg.bearer_token)).is_err() {
            return Err(ProxyError::Config(
                "bearer token contains characters not allowed in an HTTP header".to_string(),
            ));
        }
        let tls = match (endpoint.tls, cfg.ca_pem.as_deref()) {
            (false, _) => None,
            (true, Some(ca_pem)) => Some(tls_client_config(ca_pem)?),
            (true, None) => {
                return Err(ProxyError::Tls(format!(
                    "`{}` is https but no ca_pem was given; this build ships no public root store, so pass the server's CA bundle",
                    endpoint.url()
                )));
            }
        };
        Ok(Self {
            endpoint,
            bearer_token: cfg.bearer_token,
            tls,
            max_retries: cfg.max_retries,
            session_id: None,
            protocol_version: None,
            client_host: client_host(),
        })
    }
}

impl HttpMcpClient {
    /// Connect only to the leaf certificate named by a verified SACE invitation.
    pub fn new_pinned(
        endpoint_url: &str,
        bearer_token: String,
        sha256: [u8; 32],
    ) -> Result<Self, ProxyError> {
        let endpoint = Endpoint::parse(endpoint_url)?;
        if !endpoint.tls {
            return Err(ProxyError::Config(
                "pinned connections require HTTPS".into(),
            ));
        }
        if HeaderValue::from_str(&format!("Bearer {bearer_token}")).is_err() {
            return Err(ProxyError::Config("invalid Bearer token".into()));
        }
        let tls = crate::tls_pin::client_config(sha256)
            .map_err(|error| ProxyError::Tls(error.to_string()))?;
        Ok(Self {
            endpoint,
            bearer_token,
            tls: Some(tls),
            max_retries: 0,
            session_id: None,
            protocol_version: None,
            client_host: client_host(),
        })
    }

    pub fn new(cfg: &ProxyConfig) -> Result<Self, ProxyError> {
        Self::try_from(cfg.clone())
    }

    /// The `Mcp-Session-Id` captured from the server, once `initialize` has been answered.
    pub fn session_id(&self) -> Option<&str> {
        self.session_id.as_deref()
    }

    /// The protocol version `initialize` negotiated (sent as `MCP-Protocol-Version`), if any.
    pub fn protocol_version(&self) -> Option<&str> {
        self.protocol_version.as_deref()
    }

    /// Resume a session that another process initialized: later requests carry `session_id`
    /// (and `protocol_version`) without a fresh `initialize`, so server-side session state such
    /// as an open transaction survives across short-lived CLI invocations.
    pub fn restore_session(&mut self, session_id: String, protocol_version: Option<String>) {
        self.session_id = Some(session_id);
        self.protocol_version = protocol_version;
    }

    /// `POST` one JSON-RPC message (request, notification, response or batch) and return every
    /// JSON-RPC message the server answered with: none for `202 Accepted`, one for an
    /// `application/json` body, any number for a `text/event-stream` body.
    pub async fn send(&mut self, message: &Value) -> Result<Vec<Value>, ProxyError> {
        self.send_inner(message, None).await
    }

    /// Like [`Self::send`], but every JSON-RPC notification of a streamed (`text/event-stream`)
    /// reply, e.g. `notifications/progress`, goes to `notifications` as soon as it arrives instead
    /// of being returned; the returned messages are the remaining replies.
    pub async fn send_with_notifications(
        &mut self,
        message: &Value,
        notifications: &mpsc::UnboundedSender<Value>,
    ) -> Result<Vec<Value>, ProxyError> {
        self.send_inner(message, Some(notifications)).await
    }

    async fn send_inner(
        &mut self,
        message: &Value,
        sink: Option<&NotificationSink>,
    ) -> Result<Vec<Value>, ProxyError> {
        let body = Bytes::from(serde_json::to_vec(message)?);
        let key = idempotency_key(self.session_id.as_deref(), message);
        let response = self
            .execute(
                &Method::POST,
                &self.endpoint,
                &body,
                key.as_deref(),
                "application/json, text/event-stream",
                sink,
            )
            .await?;
        if let Some(session_id) = header_string(&response.headers, MCP_SESSION_ID) {
            self.session_id = Some(session_id);
        }
        if !response.status.is_success() {
            // A refusal that carries a JSON-RPC error (bad session, idempotency conflict, auth)
            // reaches the client verbatim; anything else becomes a proxy error.
            return match serde_json::from_slice::<Value>(&response.body) {
                Ok(reply) if reply.get("jsonrpc").is_some() && reply.get("error").is_some() => {
                    Ok(vec![reply])
                }
                _ => Err(status_error(&self.endpoint, &response)),
            };
        }
        let replies = parse_messages(&response)?;
        if message.get("method").and_then(Value::as_str) == Some("initialize") {
            let negotiated = replies
                .iter()
                .find_map(|reply| reply.pointer("/result/protocolVersion")?.as_str());
            if let Some(version) = negotiated {
                self.protocol_version = Some(version.to_string());
            }
        }
        Ok(replies)
    }

    /// `GET` a [`DeltaBundle`] from `delta_url` (origin-relative `/v1/...` or an absolute URL on
    /// the configured endpoint's origin) with Bearer auth and the same bounded retries.
    pub async fn fetch_delta(&self, delta_url: &str) -> Result<DeltaBundle, ProxyError> {
        let target = self.endpoint.resolve(delta_url)?;
        let response = self
            .execute(
                &Method::GET,
                &target,
                &Bytes::new(),
                None,
                "application/json",
                None,
            )
            .await?;
        if !response.status.is_success() {
            return Err(status_error(&target, &response));
        }
        Ok(serde_json::from_slice(&response.body)?)
    }

    /// `GET` (`body: None`) or `POST` (`body: Some(json)`) a plain JSON REST resource at `target`
    /// (origin-relative `/v1/...` or an absolute URL on the configured endpoint's origin) with
    /// Bearer auth and the same bounded retries, returning the HTTP status and the JSON reply
    /// (`Null` for an empty 2xx body).
    ///
    /// Unlike [`Self::fetch_delta`], a non-2xx reply whose body is JSON is returned as data, so
    /// callers can surface structured refusals (e.g. a `409` conflict report); a non-2xx reply
    /// without a JSON body becomes [`ProxyError::Status`].
    pub async fn request_json(
        &self,
        target: &str,
        body: Option<&Value>,
    ) -> Result<(StatusCode, Value), ProxyError> {
        let target = self.endpoint.resolve(target)?;
        let (method, bytes) = match body {
            Some(value) => (Method::POST, Bytes::from(serde_json::to_vec(value)?)),
            None => (Method::GET, Bytes::new()),
        };
        let response = self
            .execute(&method, &target, &bytes, None, "application/json", None)
            .await?;
        if response.body.iter().all(u8::is_ascii_whitespace) {
            return if response.status.is_success() {
                Ok((response.status, Value::Null))
            } else {
                Err(status_error(&target, &response))
            };
        }
        match serde_json::from_slice::<Value>(&response.body) {
            Ok(value) => Ok((response.status, value)),
            Err(e) if response.status.is_success() => Err(ProxyError::Json(e)),
            Err(_) => Err(status_error(&target, &response)),
        }
    }

    /// Send one request, retrying transient failures with the identical body and key.
    async fn execute(
        &self,
        method: &Method,
        target: &Endpoint,
        body: &Bytes,
        idempotency_key: Option<&str>,
        accept: &str,
        sink: Option<&NotificationSink>,
    ) -> Result<HttpResponse, ProxyError> {
        let mut attempt: u32 = 0;
        loop {
            let request =
                self.build_request(method, target, body.clone(), idempotency_key, accept)?;
            let outcome = round_trip(target, self.tls.as_ref(), request, sink).await;
            let delay = match &outcome {
                Ok(response) if is_retryable_status(response.status, idempotency_key.is_some()) => {
                    Some(retry_after(&response.headers).unwrap_or_else(|| backoff(attempt)))
                }
                // A streamed reply is always `200`: a transient refusal travels in its body.
                Ok(response) if idempotency_key.is_some() => {
                    streamed_transient_delay(response, attempt)
                }
                Err(error) if error.is_transient() => Some(backoff(attempt)),
                _ => None,
            };
            match delay {
                Some(delay) if attempt < self.max_retries => {
                    tokio::time::sleep(delay).await;
                    attempt += 1;
                }
                _ => return outcome,
            }
        }
    }

    fn build_request(
        &self,
        method: &Method,
        target: &Endpoint,
        body: Bytes,
        idempotency_key: Option<&str>,
        accept: &str,
    ) -> Result<Request<Full<Bytes>>, ProxyError> {
        let mut builder = Request::builder()
            .method(method.clone())
            .uri(target.path_and_query.as_str())
            .header(HOST, target.authority.as_str())
            .header(AUTHORIZATION, format!("Bearer {}", self.bearer_token))
            .header(ACCEPT, accept);
        if *method == Method::POST {
            builder = builder.header(CONTENT_TYPE, "application/json");
        }
        if let Some(session_id) = &self.session_id {
            builder = builder.header(MCP_SESSION_ID, session_id.as_str());
        }
        if let Some(version) = &self.protocol_version {
            builder = builder.header(MCP_PROTOCOL_VERSION, version.as_str());
        }
        if let Some(key) = idempotency_key {
            builder = builder.header(IDEMPOTENCY_KEY, key);
        }
        if let Some(host) = self.client_host {
            builder = builder.header(crate::git_clone::CLIENT_HOST_HEADER, host);
        }
        builder
            .body(Full::new(body))
            .map_err(|e| ProxyError::Config(format!("cannot build request: {e}")))
    }
}

/// Deterministic `Idempotency-Key` for a `tools/call` request; `None` for every other message.
///
/// The key is `sace-` + hex SHA-256 over the session id, the JSON-RPC id and the canonical
/// params, so the same call in the same session always maps to the same key and a retried call
/// is deduplicated by the server.
pub fn idempotency_key(session_id: Option<&str>, message: &Value) -> Option<String> {
    if message.get("method")?.as_str()? != "tools/call" {
        return None;
    }
    let id = message.get("id")?;
    let params = message.get("params").unwrap_or(&Value::Null);
    let mut hasher = Sha256::new();
    hasher.update(b"sace-proxy/idempotency/v1\0");
    hasher.update(session_id.unwrap_or_default().as_bytes());
    hasher.update([0]);
    hasher.update(id.to_string().as_bytes());
    hasher.update([0]);
    hasher.update(params.to_string().as_bytes());
    Some(format!("sace-{}", lower_hex(&hasher.finalize())))
}

fn lower_hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(char::from(DIGITS[usize::from(byte >> 4)]));
        out.push(char::from(DIGITS[usize::from(byte & 0x0f)]));
    }
    out
}

/// 429/502/503 are always retried. A keyed `tools/call` also retries 409: the server answers it
/// while the same `Idempotency-Key` is still executing, and replays the recorded reply once done.
fn is_retryable_status(status: StatusCode, keyed: bool) -> bool {
    matches!(status.as_u16(), 429 | 502 | 503) || (keyed && status == StatusCode::CONFLICT)
}

/// Exponential backoff: `25ms * 2^attempt`, capped at [`BACKOFF_MAX_MS`].
fn backoff(attempt: u32) -> Duration {
    let factor = 1_u64 << attempt.min(16);
    Duration::from_millis(BACKOFF_BASE_MS.saturating_mul(factor).min(BACKOFF_MAX_MS))
}

/// The retry delay for a streamed reply whose final message is a transient backend refusal
/// (compiler pool overloaded / tx busy) that a buffered reply would have signalled as HTTP
/// `429` / `409`: its `retry_after_secs` hint, else the backoff of `attempt`.
fn streamed_transient_delay(response: &HttpResponse, attempt: u32) -> Option<Duration> {
    use crate::mcp_http::rpc_code::{OVERLOADED, TX_BUSY};
    let error = response.streamed.as_ref()?.last()?.get("error")?;
    let code = error.get("code")?.as_i64()?;
    if code != OVERLOADED && code != TX_BUSY {
        return None;
    }
    let hint = error
        .pointer("/data/retry_after_secs")
        .and_then(Value::as_u64)
        .map(|secs| Duration::from_secs(secs.min(RETRY_AFTER_MAX_SECS)));
    Some(hint.unwrap_or_else(|| backoff(attempt)))
}

/// A `Retry-After: <seconds>` delay, capped at [`RETRY_AFTER_MAX_SECS`].
fn retry_after(headers: &HeaderMap) -> Option<Duration> {
    let seconds: u64 = header_string(headers, RETRY_AFTER.as_str())?
        .trim()
        .parse()
        .ok()?;
    Some(Duration::from_secs(seconds.min(RETRY_AFTER_MAX_SECS)))
}

fn header_string(headers: &HeaderMap, name: &str) -> Option<String> {
    let value = headers.get(name)?.to_str().ok()?.trim();
    (!value.is_empty()).then(|| value.to_string())
}

fn status_error(target: &Endpoint, response: &HttpResponse) -> ProxyError {
    let body: String = String::from_utf8_lossy(&response.body)
        .chars()
        .take(512)
        .collect();
    ProxyError::Status {
        status: response.status.as_u16(),
        url: target.url(),
        body,
    }
}

/// Load `ca_pem` into a `ring`-backed rustls client config (HTTP/1.1 ALPN).
fn tls_client_config(ca_pem: &Path) -> Result<Arc<rustls::ClientConfig>, ProxyError> {
    let shown = ca_pem.display();
    let pem = std::fs::read(ca_pem)
        .map_err(|e| ProxyError::Tls(format!("cannot read ca_pem {shown}: {e}")))?;
    let mut roots = rustls::RootCertStore::empty();
    for cert in rustls_pemfile::certs(&mut pem.as_slice()) {
        let cert = cert.map_err(|e| ProxyError::Tls(format!("invalid PEM in {shown}: {e}")))?;
        roots
            .add(cert)
            .map_err(|e| ProxyError::Tls(format!("bad CA certificate in {shown}: {e}")))?;
    }
    if roots.is_empty() {
        return Err(ProxyError::Tls(format!("no certificates found in {shown}")));
    }
    let mut config = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .map_err(|e| ProxyError::Tls(e.to_string()))?
    .with_root_certificates(roots)
    .with_no_client_auth();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(Arc::new(config))
}

/// One HTTP/1.1 exchange on a fresh connection (TLS-wrapped when `tls` is set).
async fn round_trip(
    target: &Endpoint,
    tls: Option<&Arc<rustls::ClientConfig>>,
    request: Request<Full<Bytes>>,
    sink: Option<&NotificationSink>,
) -> Result<HttpResponse, ProxyError> {
    let tcp = TcpStream::connect((target.host.as_str(), target.port))
        .await
        .map_err(|e| ProxyError::Transport(format!("connect {}: {e}", target.authority)))?;
    let Some(config) = tls else {
        return exchange(TokioIo::new(tcp), request, sink).await;
    };
    let server_name = ServerName::try_from(target.host.clone())
        .map_err(|e| ProxyError::Tls(format!("invalid server name `{}`: {e}", target.host)))?;
    let stream = TlsConnector::from(Arc::clone(config))
        .connect(server_name, tcp)
        .await
        .map_err(|e| {
            // A certificate or protocol rejection is permanent; anything else is transport.
            let rejected = e
                .get_ref()
                .is_some_and(|inner| inner.downcast_ref::<rustls::Error>().is_some());
            if rejected {
                ProxyError::Tls(format!("handshake with {} failed: {e}", target.authority))
            } else {
                ProxyError::Transport(format!("tls handshake with {}: {e}", target.authority))
            }
        })?;
    exchange(TokioIo::new(stream), request, sink).await
}

async fn exchange<T>(
    io: TokioIo<T>,
    request: Request<Full<Bytes>>,
    sink: Option<&NotificationSink>,
) -> Result<HttpResponse, ProxyError>
where
    T: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (mut sender, connection) = hyper::client::conn::http1::handshake(io)
        .await
        .map_err(|e| ProxyError::Transport(format!("http handshake: {e}")))?;
    let response = async {
        let response = sender
            .send_request(request)
            .await
            .map_err(|e| ProxyError::Transport(format!("send request: {e}")))?;
        let (parts, body) = response.into_parts();
        let mut body = Limited::new(body, MAX_RESPONSE_BYTES);
        let read_error = |e| ProxyError::Transport(format!("read response body: {e}"));
        if parts.status.is_success() && is_event_stream(&parts.headers) {
            // Decode as frames arrive: notifications must reach the client while the call runs.
            let mut decoder = SseDecoder::default();
            let mut streamed = Vec::new();
            let mut route = |message: Value| match sink {
                Some(sink) if is_notification(&message) => {
                    // The receiver only goes away once the caller stopped listening.
                    let _ = sink.send(message);
                }
                _ => streamed.push(message),
            };
            while let Some(frame) = body.frame().await {
                if let Ok(data) = frame.map_err(read_error)?.into_data() {
                    decoder.push(&data)?.into_iter().for_each(&mut route);
                }
            }
            decoder.finish()?.into_iter().for_each(&mut route);
            return Ok(HttpResponse {
                status: parts.status,
                headers: parts.headers,
                body: Bytes::new(),
                streamed: Some(streamed),
            });
        }
        let body = body.collect().await.map_err(read_error)?.to_bytes();
        Ok::<HttpResponse, ProxyError>(HttpResponse {
            status: parts.status,
            headers: parts.headers,
            body,
            streamed: None,
        })
    };
    tokio::pin!(response);
    // Drive the connection in the exchange future so dropping the exchange (timeout or
    // cancellation) also drops the socket, even if the upstream never sends headers.
    tokio::select! {
        result = &mut response => result,
        _ = connection => response.await,
    }
}

/// Whether `headers` declare a `text/event-stream` body.
fn is_event_stream(headers: &HeaderMap) -> bool {
    header_string(headers, CONTENT_TYPE.as_str())
        .unwrap_or_default()
        .to_ascii_lowercase()
        .starts_with("text/event-stream")
}

/// A JSON-RPC notification (a `method` and no `id`), e.g. `notifications/progress`.
fn is_notification(message: &Value) -> bool {
    message.get("method").is_some() && message.get("id").is_none()
}

/// Decode the JSON-RPC messages of a `POST` reply (`202`/empty, JSON, or an SSE stream).
fn parse_messages(response: &HttpResponse) -> Result<Vec<Value>, ProxyError> {
    if response.status == StatusCode::ACCEPTED {
        return Ok(Vec::new());
    }
    if let Some(streamed) = &response.streamed {
        return Ok(streamed.clone());
    }
    if response.body.iter().all(u8::is_ascii_whitespace) {
        return Ok(Vec::new());
    }
    if is_event_stream(&response.headers) {
        return parse_event_stream(&response.body);
    }
    Ok(vec![serde_json::from_slice(&response.body)?])
}

/// Incremental `text/event-stream` decoder: feed body chunks as they arrive (a chunk may end
/// mid-line, mid-`\r\n` or mid-UTF-8 character); every complete event's `data:` payload is
/// yielded as JSON. Comments (`: keepalive`), `event:` and `id:` fields are skipped.
#[derive(Debug, Default)]
struct SseDecoder {
    /// Bytes after the last complete line.
    pending: Vec<u8>,
    /// `data:` lines of the event being assembled.
    data: String,
}

impl SseDecoder {
    /// Consume `chunk`; returns the events it completed.
    fn push(&mut self, chunk: &[u8]) -> Result<Vec<Value>, ProxyError> {
        self.pending.extend_from_slice(chunk);
        let mut messages = Vec::new();
        let mut start = 0;
        while let Some(offset) = self.pending[start..].iter().position(|b| *b == b'\n') {
            let end = start + offset;
            Self::line(&mut self.data, &self.pending[start..end], &mut messages)?;
            start = end + 1;
        }
        self.pending.drain(..start);
        Ok(messages)
    }

    /// End of body: an unterminated last line and event still count.
    fn finish(&mut self) -> Result<Vec<Value>, ProxyError> {
        let mut messages = Vec::new();
        let rest = std::mem::take(&mut self.pending);
        if !rest.is_empty() {
            Self::line(&mut self.data, &rest, &mut messages)?;
        }
        Self::line(&mut self.data, b"", &mut messages)?;
        Ok(messages)
    }

    fn line(data: &mut String, line: &[u8], messages: &mut Vec<Value>) -> Result<(), ProxyError> {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        let line = std::str::from_utf8(line)
            .map_err(|e| ProxyError::Transport(format!("event stream is not utf-8: {e}")))?;
        if line.is_empty() {
            if !data.is_empty() {
                messages.push(serde_json::from_str(data)?);
                data.clear();
            }
        } else if let Some(rest) = line.strip_prefix("data:") {
            if !data.is_empty() {
                data.push('\n');
            }
            data.push_str(rest.strip_prefix(' ').unwrap_or(rest));
        }
        Ok(())
    }
}

/// Collect the JSON payload of every `data:` event in a buffered `text/event-stream` body.
fn parse_event_stream(body: &[u8]) -> Result<Vec<Value>, ProxyError> {
    let mut decoder = SseDecoder::default();
    let mut messages = decoder.push(body)?;
    messages.extend(decoder.finish()?);
    Ok(messages)
}

fn rpc_error(id: &Value, code: i64, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

/// Ids of the requests in `message` (a single request or a batch) that expect a reply.
fn request_ids(message: &Value) -> Vec<Value> {
    let is_request = |m: &Value| m.get("method").is_some();
    match message {
        Value::Array(batch) => batch
            .iter()
            .filter(|m| is_request(m))
            .filter_map(|m| m.get("id").cloned())
            .collect(),
        single if is_request(single) => single.get("id").cloned().into_iter().collect(),
        _ => Vec::new(),
    }
}

/// Default deadline [`proxy_lines`] gives one request to produce its reply or its next progress
/// notification: the hard cap on a `run_tests` timeout
/// ([`sace_mcp::test_runner::HARD_MAX_TIMEOUT_MS`], one hour) plus ten minutes of headroom for
/// queueing and materialization, so a valid `run_tests` run is never cut short while a wedged
/// call still fails instead of hanging until the MCP client gives up.
pub const DEFAULT_CALL_TIMEOUT: Duration =
    Duration::from_millis(sace_mcp::test_runner::HARD_MAX_TIMEOUT_MS + 600_000);

/// JSON-RPC id of the `initialize` the proxy replays on its own after `SESSION_NOT_FOUND`.
const REINIT_REQUEST_ID: &str = "sace-proxy-reinitialize";

/// State [`proxy_lines_with`] keeps across the requests of one stdio connection.
#[derive(Debug)]
struct ProxySession {
    client: HttpMcpClient,
    generation: u64,
    /// `params` of the client's last successful `initialize`, replayed after `SESSION_NOT_FOUND`.
    init_params: Option<Value>,
    /// Set once the server failed the version handshake: every later request is refused with it
    /// (until the client sends a new `initialize`).
    mismatch: Option<String>,
}

/// Why [`proxy_lines_with`] could not relay one client request.
#[derive(Debug, thiserror::Error)]
enum ForwardError {
    /// The upstream exchange itself failed.
    #[error(transparent)]
    Upstream(#[from] ProxyError),
    /// The server's SACE protocol or minor version differs from this proxy's build.
    #[error("{0}")]
    VersionMismatch(String),
    /// Neither a reply nor a progress notification arrived within the call deadline.
    #[error(
        "no reply or progress from the server within {0:?}; gave up waiting (the call may still finish server-side: resending the same `tools/call` with the same id replays its recorded result; `sace-server proxy --call-timeout-secs` raises the deadline)"
    )]
    CallTimeout(Duration),
    /// Replaying `initialize` after `SESSION_NOT_FOUND` did not yield a new session.
    #[error("re-initialize after SESSION_NOT_FOUND failed: {0}")]
    Reinitialize(String),
}

/// The JSON-RPC error code `sace-server proxy` answers a request that failed with `error`.
fn error_rpc_code(error: &ForwardError) -> i64 {
    use crate::mcp_http::rpc_code::{PROXY_CALL_TIMEOUT, PROXY_VERSION_MISMATCH};
    match error {
        ForwardError::VersionMismatch(_) => PROXY_VERSION_MISMATCH,
        ForwardError::CallTimeout(_) => PROXY_CALL_TIMEOUT,
        ForwardError::Upstream(_) | ForwardError::Reinitialize(_) => UPSTREAM_ERROR_CODE,
    }
}

/// Compare the server identity in an `initialize` reply with this build. `Err` carries an
/// actionable diagnostic when the SACE protocol (`_meta["dev.sace/protocol"]`) or the
/// `major.minor` of `serverInfo.version` differs. A refusal (no `result`) or a server that is not
/// `sace-server` passes unchecked; a server too old to report its protocol is judged by version.
fn check_server_compat(replies: &[Value]) -> Result<(), String> {
    use crate::mcp_http::{META_SACE_PROTOCOL, SACE_PROTOCOL_VERSION};
    let Some(result) = replies.iter().find_map(|reply| reply.get("result")) else {
        return Ok(());
    };
    if result.pointer("/serverInfo/name").and_then(Value::as_str) != Some("sace-server") {
        return Ok(());
    }
    let ours = env!("CARGO_PKG_VERSION");
    let theirs = result
        .pointer("/serverInfo/version")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let protocol = result
        .get("_meta")
        .and_then(|meta| meta.get(META_SACE_PROTOCOL))
        .and_then(Value::as_u64);
    let protocol_ok = protocol.is_none_or(|protocol| protocol == SACE_PROTOCOL_VERSION);
    if protocol_ok && major_minor(theirs) == major_minor(ours) {
        return Ok(());
    }
    let protocol = protocol.map_or_else(|| "unreported".to_string(), |p| p.to_string());
    Err(format!(
        "sace-server proxy/server version mismatch: this proxy is {ours} (protocol \
         {SACE_PROTOCOL_VERSION}) but the server is {theirs} (protocol {protocol}); run one \
         version on both sides: restart your MCP client so it relaunches `sace-server proxy` from \
         the current binary (`sace-server upgrade --stop-stale-proxies` ends stale proxies), or \
         upgrade the server"
    ))
}

/// `(major, minor)` of a `major.minor.patch` version string; `None` when unparsable.
fn major_minor(version: &str) -> Option<(u64, u64)> {
    let mut parts = version.trim().split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    Some((major, minor))
}

/// Whether `reply` is the server's `SESSION_NOT_FOUND` refusal (`-32002`).
fn is_session_not_found(reply: &Value) -> bool {
    reply.pointer("/error/code").and_then(Value::as_i64)
        == Some(crate::mcp_http::rpc_code::SESSION_NOT_FOUND)
}

/// Send one client message upstream with the version handshake and `SESSION_NOT_FOUND` recovery
/// applied (streamed notifications go to `sink`):
/// - an `initialize` reply is checked by [`check_server_compat`]; a mismatch fails it and every
///   later request with [`ForwardError::VersionMismatch`], and a match caches its `params`;
/// - any other request answered with `SESSION_NOT_FOUND` after a successful `initialize` makes
///   the proxy [`reinitialize`] and retry it once (its `Idempotency-Key` changes with the new
///   session, as it must).
async fn relay(
    session: &RwLock<ProxySession>,
    message: &Value,
    sink: &NotificationSink,
) -> Result<Vec<Value>, ForwardError> {
    if message.get("method").and_then(Value::as_str) == Some("initialize") {
        let mut session = session.write().await;
        session.mismatch = None;
        let mut client = session.client.clone();
        let replies = client.send_with_notifications(message, sink).await?;
        if let Err(diagnostic) = check_server_compat(&replies) {
            session.mismatch = Some(diagnostic.clone());
            return Err(ForwardError::VersionMismatch(diagnostic));
        }
        if replies.iter().any(|reply| reply.get("result").is_some()) {
            let params = message.get("params").cloned().unwrap_or_else(|| json!({}));
            session.init_params = Some(params);
            session.generation += 1;
        }
        session.client = client;
        return Ok(replies);
    }
    let (mut client, generation, can_reinitialize) = {
        let session = session.read().await;
        if let Some(diagnostic) = &session.mismatch {
            return Err(ForwardError::VersionMismatch(diagnostic.clone()));
        }
        (
            session.client.clone(),
            session.generation,
            session.init_params.is_some(),
        )
    };
    let replies = client.send_with_notifications(message, sink).await?;
    if !can_reinitialize || !replies.iter().any(is_session_not_found) {
        return Ok(replies);
    }
    let mut client = {
        let mut session = session.write().await;
        if let Some(diagnostic) = &session.mismatch {
            return Err(ForwardError::VersionMismatch(diagnostic.clone()));
        }
        if session.generation == generation {
            reinitialize(&mut session).await?;
        }
        session.client.clone()
    };
    Ok(client.send_with_notifications(message, sink).await?)
}

/// Start a fresh upstream session after `SESSION_NOT_FOUND` (e.g. the server restarted with a
/// new session key): forget the stale session, replay the client's cached `initialize` params
/// under a proxy-owned id, re-run the version handshake on the reply, adopt the new
/// `Mcp-Session-Id`, and send `notifications/initialized`. The replayed `initialize` reply is
/// not shown to the client.
async fn reinitialize(session: &mut ProxySession) -> Result<(), ForwardError> {
    let Some(params) = session.init_params.clone() else {
        return Ok(());
    };
    eprintln!(
        "sace-server proxy: upstream session not found (server restarted or rotated its session key); re-initializing"
    );
    let mut client = session.client.clone();
    client.session_id = None;
    client.protocol_version = None;
    let initialize = json!({
        "jsonrpc": "2.0",
        "id": REINIT_REQUEST_ID,
        "method": "initialize",
        "params": params,
    });
    let replies = client.send(&initialize).await?;
    if let Err(diagnostic) = check_server_compat(&replies) {
        session.mismatch = Some(diagnostic.clone());
        return Err(ForwardError::VersionMismatch(diagnostic));
    }
    if client.session_id.is_none() || !replies.iter().any(|reply| reply.get("result").is_some()) {
        let why = replies
            .iter()
            .find_map(|reply| reply.get("error"))
            .map_or_else(|| "no session was assigned".to_string(), Value::to_string);
        return Err(ForwardError::Reinitialize(why));
    }
    client
        .send(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }))
        .await?;
    session.client = client;
    session.generation += 1;
    Ok(())
}

pub async fn run_stdio_proxy(cfg: ProxyConfig) -> Result<(), ProxyError> {
    run_stdio_client(HttpMcpClient::try_from(cfg)?).await
}

/// [`proxy_lines_with`] under the default per-call deadline ([`DEFAULT_CALL_TIMEOUT`]).
pub async fn proxy_lines<R, W>(
    client: &mut HttpMcpClient,
    input: R,
    output: &mut W,
) -> Result<(), ProxyError>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    proxy_lines_with(client, input, output, Some(DEFAULT_CALL_TIMEOUT)).await
}

/// Forward newline-delimited JSON-RPC from `input` through `client`, writing every reply to
/// `output` as one line. A request that fails upstream is answered with a JSON-RPC error
/// ([`UPSTREAM_ERROR_CODE`], `PROXY_VERSION_MISMATCH` or `PROXY_CALL_TIMEOUT` from
/// [`crate::mcp_http::rpc_code`]) instead of ending the proxy; diagnostics go to stderr, never to
/// `output`. Returns cleanly at EOF.
///
/// Three guards keep a stale or wedged proxy from hanging its client (issue #138):
/// - **Handshake:** an `initialize` reply whose `_meta["dev.sace/protocol"]` or
///   `serverInfo.version` (`major.minor`) differs from this build fails that `initialize`, and
///   every later request, at once with a diagnostic naming both versions.
/// - **Call deadline:** a request that gets neither its reply nor a progress notification within
///   `call_timeout` is answered with a timeout error; every progress notification restarts the
///   deadline, so a call that keeps streaming is never cut off. `None` waits forever.
/// - **Re-initialize:** a `SESSION_NOT_FOUND` (`-32002`) reply makes the proxy replay the
///   client's cached `initialize` params plus `notifications/initialized` once, adopt the new
///   session id, and retry the call.
pub async fn proxy_lines_with<R, W>(
    client: &mut HttpMcpClient,
    input: R,
    output: &mut W,
    call_timeout: Option<Duration>,
) -> Result<(), ProxyError>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let session = RwLock::new(ProxySession {
        client: client.clone(),
        generation: 0,
        init_params: None,
        mismatch: None,
    });
    let (frames, mut received) = mpsc::channel::<OutputFrame>(32);
    let write = async {
        while let Some((request, mut frame)) = received.recv().await {
            if request.is_none_or(|request| request.retain_frame(&mut frame)) {
                write_line(output, &frame).await?;
            }
        }
        output.flush().await?;
        Ok(())
    };
    let result = tokio::try_join!(read_requests(&session, input, frames, call_timeout), write);
    *client = session.into_inner().client;
    result.map(|_| ())
}

type OutputFrame = (Option<Arc<PendingRequest>>, Value);
type OutputFrames = mpsc::Sender<OutputFrame>;

/// JSON serialization distinguishes string IDs (including numeric strings) from numbers.
fn cancellation_key(id: &Value) -> Option<String> {
    (id.is_string() || id.is_number()).then(|| id.to_string())
}

struct PendingRequest {
    ids: BTreeMap<String, AtomicBool>,
    abort: AbortHandle,
}

impl PendingRequest {
    fn cancel(&self, key: &str) {
        if let Some(cancelled) = self.ids.get(key) {
            cancelled.store(true, Ordering::Relaxed);
        }
        // A JSON-RPC batch shares one upstream exchange. Keep it alive for any other IDs.
        if self.ids.values().all(|flag| flag.load(Ordering::Relaxed)) {
            self.abort.abort();
        }
    }

    fn retain_frame(&self, frame: &mut Value) -> bool {
        if !self.ids.is_empty() && self.ids.values().all(|flag| flag.load(Ordering::Relaxed)) {
            return false;
        }
        let active = |reply: &Value| {
            reply
                .get("id")
                .and_then(cancellation_key)
                .and_then(|key| self.ids.get(&key))
                .is_none_or(|flag| !flag.load(Ordering::Relaxed))
        };
        if let Some(batch) = frame.as_array_mut() {
            batch.retain(active);
            return !batch.is_empty();
        }
        active(frame)
    }
}

async fn read_requests<R: AsyncBufRead + Unpin>(
    session: &RwLock<ProxySession>,
    input: R,
    frames: OutputFrames,
    call_timeout: Option<Duration>,
) -> Result<(), ProxyError> {
    let mut lines = input.lines();
    let mut eof = false;
    let mut requests = FuturesUnordered::new();
    let mut pending = BTreeMap::<String, Arc<PendingRequest>>::new();
    let mut handshake: Option<watch::Receiver<()>> = None;

    while !eof || !requests.is_empty() {
        tokio::select! {
            Some(request) = requests.next(), if !requests.is_empty() => {
                let request: Arc<PendingRequest> = request;
                for key in request.ids.keys() {
                    if pending.get(key).is_some_and(|current| Arc::ptr_eq(current, &request)) {
                        pending.remove(key);
                    }
                }
            }
            line = lines.next_line(), if !eof => {
                let Some(line) = line? else {
                    eof = true;
                    continue;
                };
                if line.trim().is_empty() {
                    continue;
                }
                let message: Value = match serde_json::from_str(&line) {
                    Ok(message) => message,
                    Err(error) => {
                        let reply = rpc_error(&Value::Null, -32700, &format!("parse error: {error}"));
                        let _ = frames.send((None, reply)).await;
                        continue;
                    }
                };
                let method = message.get("method").and_then(Value::as_str);
                if method == Some("notifications/cancelled") && is_notification(&message) {
                    if let Some(key) = message.pointer("/params/requestId").and_then(cancellation_key)
                        && let Some(request) = pending.get(&key)
                    {
                        request.cancel(&key);
                    }
                    continue;
                }

                let (abort, registration) = AbortHandle::new_pair();
                let request = Arc::new(PendingRequest {
                    ids: request_ids(&message).iter().filter_map(cancellation_key)
                        .map(|key| (key, AtomicBool::new(false))).collect(),
                    abort,
                });
                for key in request.ids.keys() {
                    pending.insert(key.clone(), Arc::clone(&request));
                }
                let previous = handshake.clone();
                // Subsequent requests must see the new session and cannot overtake either
                // phase of the handshake, even if the client has already pipelined its input.
                let gate = matches!(method, Some("initialize" | "notifications/initialized"))
                    .then(|| {
                        let (done, next) = watch::channel(());
                        handshake = Some(next);
                        done
                    });
                let frames = frames.clone();
                requests.push(async move {
                    // Even a cancelled handshake cannot let later requests overtake the
                    // handshake it depended on.
                    if let Some(mut previous) = previous {
                        let _ = previous.changed().await;
                    }
                    let send = run_request(session, &message, &frames, &request, call_timeout);
                    let _ = Abortable::new(send, registration).await;
                    drop(gate);
                    request
                });
            }
        }
    }
    Ok(())
}

async fn run_request(
    session: &RwLock<ProxySession>,
    message: &Value,
    frames: &OutputFrames,
    request: &Arc<PendingRequest>,
    call_timeout: Option<Duration>,
) {
    let (sink, mut notifications) = mpsc::unbounded_channel();
    let outcome = {
        let mut send = std::pin::pin!(relay(session, message, &sink));
        let mut deadline = std::pin::pin!(tokio::time::sleep(call_timeout.unwrap_or_default()));
        loop {
            tokio::select! {
                biased;
                Some(note) = notifications.recv() => {
                    if note.get("method").and_then(Value::as_str) == Some("notifications/progress") {
                        let now = tokio::time::Instant::now();
                        if let Some(at) = call_timeout.and_then(|timeout| now.checked_add(timeout)) {
                            deadline.as_mut().reset(at);
                        }
                    }
                    let _ = frames.send((Some(Arc::clone(request)), note)).await;
                }
                outcome = &mut send => break outcome,
                () = &mut deadline, if call_timeout.is_some() => {
                    break Err(ForwardError::CallTimeout(call_timeout.unwrap_or_default()));
                }
            }
        }
    };
    // Notifications that raced the final reply still precede it.
    while let Ok(note) = notifications.try_recv() {
        let _ = frames.send((Some(Arc::clone(request)), note)).await;
    }
    let replies = outcome.unwrap_or_else(|error| {
        let text = format!("sace-server proxy: {error}");
        eprintln!("{text}");
        let code = error_rpc_code(&error);
        request_ids(message)
            .iter()
            .map(|id| rpc_error(id, code, &text))
            .collect()
    });
    for mut reply in replies {
        // HTTP-level JSON-RPC refusals have a null ID. Each single-message exchange has the
        // originating ID available even when the server refused before parsing the body.
        if reply.get("id") == Some(&Value::Null)
            && reply.get("error").is_some()
            && message.get("method").is_some()
            && let Some(id) = message
                .get("id")
                .filter(|id| id.is_string() || id.is_number())
        {
            reply["id"] = id.clone();
        }
        let _ = frames.send((Some(Arc::clone(request)), reply)).await;
    }
}

/// Write one JSON-RPC message as a line and flush it.
async fn write_line<W>(output: &mut W, message: &Value) -> Result<(), ProxyError>
where
    W: AsyncWrite + Unpin,
{
    let mut bytes = serde_json::to_vec(message)?;
    bytes.push(b'\n');
    output.write_all(&bytes).await?;
    output.flush().await?;
    Ok(())
}

/// Fetch the [`DeltaBundle`] at `delta_url` with Bearer auth and apply it to `out_dir` with
/// [`delta::apply_delta_to_dir`], so a VM can overlay a staged tx before running local tests.
pub async fn fetch_and_apply_delta(
    cfg: &ProxyConfig,
    delta_url: &str,
    out_dir: &Path,
) -> Result<delta::ApplyDeltaReport, ProxyError> {
    let bundle = HttpMcpClient::new(cfg)?.fetch_delta(delta_url).await?;
    let out_dir = out_dir.to_path_buf();
    tokio::task::spawn_blocking(move || delta::apply_delta_to_dir(&bundle, &out_dir))
        .await
        .map_err(|e| ProxyError::Delta(format!("apply task failed: {e}")))?
        .map_err(|e| ProxyError::Delta(e.to_string()))
}

pub(crate) async fn run_stdio_client(client: HttpMcpClient) -> Result<(), ProxyError> {
    run_stdio_client_with(client, Some(DEFAULT_CALL_TIMEOUT)).await
}

/// Run `client` as a stdio proxy ([`proxy_lines_with`] over this process's stdin / stdout) with
/// the per-call deadline `call_timeout` (`None` waits forever).
pub async fn run_stdio_client_with(
    mut client: HttpMcpClient,
    call_timeout: Option<Duration>,
) -> Result<(), ProxyError> {
    #[cfg(unix)]
    let (input, output) = {
        use std::os::fd::AsFd;
        (
            std::io::stdin().as_fd().try_clone_to_owned()?,
            std::io::stdout().as_fd().try_clone_to_owned()?,
        )
    };
    #[cfg(windows)]
    let (input, output) = {
        use std::os::windows::io::AsHandle;
        (
            std::io::stdin().as_handle().try_clone_to_owned()?,
            std::io::stdout().as_handle().try_clone_to_owned()?,
        )
    };
    let stdin = tokio::fs::File::from_std(std::fs::File::from(input));
    let mut stdout = tokio::fs::File::from_std(std::fs::File::from(output));
    proxy_lines_with(
        &mut client,
        BufReader::new(stdin),
        &mut stdout,
        call_timeout,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::{
        DEFAULT_CALL_TIMEOUT, Endpoint, HttpMcpClient, IDEMPOTENCY_KEY, MCP_PROTOCOL_VERSION,
        MCP_SESSION_ID, ProxyConfig, ProxyError, REINIT_REQUEST_ID, SseDecoder,
        UPSTREAM_ERROR_CODE, check_server_compat, fetch_and_apply_delta, idempotency_key,
        lower_hex, major_minor, parse_event_stream, proxy_lines, proxy_lines_with,
    };
    use crate::delta::{ApplyDeltaReport, DeltaBundle, DeltaFile};
    use crate::mcp_http::{META_SACE_PROTOCOL, SACE_PROTOCOL_VERSION, rpc_code};
    use bytes::Bytes;
    use http::{Request, Response};
    use http_body_util::{BodyExt, Full};
    use hyper::body::Incoming;
    use hyper_util::rt::TokioIo;
    use serde_json::{Value, json};
    use sha2::{Digest, Sha256};
    use std::collections::{BTreeMap, VecDeque};
    use std::convert::Infallible;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader, DuplexStream, Lines};
    use tokio::net::TcpListener;
    use tokio::sync::mpsc;
    use tokio_rustls::TlsAcceptor;

    /// One request the scripted server received.
    #[derive(Debug, Clone)]
    struct Seen {
        method: String,
        path: String,
        headers: BTreeMap<String, String>,
        body: Vec<u8>,
    }

    impl Seen {
        fn header(&self, name: &str) -> Option<&str> {
            self.headers.get(name).map(String::as_str)
        }

        fn json(&self) -> Value {
            serde_json::from_slice(&self.body).unwrap()
        }
    }

    /// One scripted reply.
    #[derive(Debug, Clone)]
    struct Reply {
        status: u16,
        headers: Vec<(&'static str, String)>,
        body: String,
    }

    impl Reply {
        fn json(status: u16, body: &Value) -> Self {
            Self {
                status,
                headers: vec![("content-type", "application/json".to_string())],
                body: body.to_string(),
            }
        }

        fn sse(body: &Value) -> Self {
            Self {
                status: 200,
                headers: vec![("content-type", "text/event-stream".to_string())],
                body: format!("event: message\ndata: {body}\n\n"),
            }
        }

        fn status(status: u16) -> Self {
            Self {
                status,
                headers: Vec::new(),
                body: String::new(),
            }
        }

        fn with_header(mut self, name: &'static str, value: &str) -> Self {
            self.headers.push((name, value.to_string()));
            self
        }
    }

    /// Scripted HTTP(S) server state: replies served in order, every request recorded.
    #[derive(Debug, Clone, Default)]
    struct Script {
        replies: Arc<Mutex<VecDeque<Reply>>>,
        seen: Arc<Mutex<Vec<Seen>>>,
    }

    impl Script {
        async fn answer(&self, request: Request<Incoming>) -> Response<Full<Bytes>> {
            let (parts, body) = request.into_parts();
            let body = body.collect().await.unwrap().to_bytes().to_vec();
            let headers = parts
                .headers
                .iter()
                .map(|(k, v)| (k.as_str().to_string(), v.to_str().unwrap().to_string()))
                .collect();
            self.seen.lock().unwrap().push(Seen {
                method: parts.method.to_string(),
                path: parts.uri.to_string(),
                headers,
                body,
            });
            let reply = self
                .replies
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| Reply::status(500));
            let mut builder = Response::builder().status(reply.status);
            for (name, value) in &reply.headers {
                builder = builder.header(*name, value.as_str());
            }
            builder.body(Full::new(Bytes::from(reply.body))).unwrap()
        }

        fn seen(&self) -> Vec<Seen> {
            self.seen.lock().unwrap().clone()
        }
    }

    /// Start a scripted server on `127.0.0.1` (TLS when `tls` is set); returns its port.
    async fn start(tls: Option<TlsAcceptor>, replies: Vec<Reply>) -> (u16, Script) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let script = Script {
            replies: Arc::new(Mutex::new(replies.into())),
            seen: Arc::default(),
        };
        let server_script = script.clone();
        tokio::spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                let tls = tls.clone();
                let script = server_script.clone();
                tokio::spawn(async move {
                    let service = hyper::service::service_fn(move |request| {
                        let script = script.clone();
                        async move { Ok::<_, Infallible>(script.answer(request).await) }
                    });
                    let http = hyper::server::conn::http1::Builder::new();
                    match tls {
                        None => {
                            let _ = http.serve_connection(TokioIo::new(tcp), service).await;
                        }
                        Some(acceptor) => {
                            if let Ok(stream) = acceptor.accept(tcp).await {
                                let _ = http.serve_connection(TokioIo::new(stream), service).await;
                            }
                        }
                    }
                });
            }
        });
        (port, script)
    }

    /// A private CA plus a server certificate for `localhost` / `127.0.0.1` signed by it.
    struct Pki {
        ca_pem: String,
        acceptor: TlsAcceptor,
    }

    fn pki() -> Pki {
        let ca_key = rcgen::KeyPair::generate().unwrap();
        let mut ca_params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
        ca_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        ca_params
            .distinguished_name
            .push(rcgen::DnType::CommonName, "sace proxy test ca");
        ca_params.key_usages = vec![
            rcgen::KeyUsagePurpose::KeyCertSign,
            rcgen::KeyUsagePurpose::CrlSign,
            rcgen::KeyUsagePurpose::DigitalSignature,
        ];
        let ca = ca_params.self_signed(&ca_key).unwrap();
        let issuer = rcgen::Issuer::from_params(&ca_params, &ca_key);
        let leaf_key = rcgen::KeyPair::generate().unwrap();
        let leaf_params =
            rcgen::CertificateParams::new(vec!["localhost".to_string(), "127.0.0.1".to_string()])
                .unwrap();
        let leaf = leaf_params.signed_by(&leaf_key, &issuer).unwrap();
        let config = rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![leaf.der().clone()],
            rustls::pki_types::PrivateKeyDer::Pkcs8(leaf_key.serialize_der().into()),
        )
        .unwrap();
        Pki {
            ca_pem: ca.pem(),
            acceptor: TlsAcceptor::from(Arc::new(config)),
        }
    }

    fn scratch_dir(tag: &str) -> PathBuf {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("sace-proxy-test-{}-{tag}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_ca(pem: &str, tag: &str) -> (PathBuf, PathBuf) {
        let dir = scratch_dir(tag);
        let path = dir.join("ca.pem");
        std::fs::write(&path, pem).unwrap();
        (dir, path)
    }

    fn config(endpoint_url: String, ca_pem: Option<PathBuf>, max_retries: u32) -> ProxyConfig {
        ProxyConfig {
            endpoint_url,
            bearer_token: "tok-19".to_string(),
            ca_pem,
            max_retries,
        }
    }

    fn output_lines(output: &[u8]) -> Vec<Value> {
        std::str::from_utf8(output)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    fn tools_call(id: u64, path: &str) -> Value {
        json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": { "name": "read_container", "arguments": { "path": path } }
        })
    }

    async fn test_endpoint(app: axum::Router) -> (HttpMcpClient, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}/mcp", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (
            HttpMcpClient::new(&config(endpoint, None, 0)).unwrap(),
            server,
        )
    }

    async fn next_frame(output: &mut Lines<BufReader<DuplexStream>>) -> Value {
        serde_json::from_str(&output.next_line().await.unwrap().unwrap()).unwrap()
    }

    fn reply(id: Value) -> Value {
        let mut response = json!({"jsonrpc": "2.0", "result": {"body": "x".repeat(1024)}});
        response["id"] = id;
        response
    }

    async fn send_event(sender: &mpsc::Sender<Result<Bytes, Infallible>>, message: &Value) {
        sender
            .send(Ok(Bytes::from(format!("data: {message}\n\n"))))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn stalled_requests_allow_fast_replies_and_cancellation_closes_only_the_matching_stream()
    {
        use axum::{Json, Router, body::Body, response::IntoResponse as _, routing::post};
        use tokio_stream::wrappers::ReceiverStream;

        let (opened, mut streams) = mpsc::channel(2);
        let app = Router::new().route(
            "/mcp",
            post(move |Json(msg): Json<Value>| async move {
                let id = msg["id"].clone();
                if id == 7 || id == "7" {
                    let (sender, body) = mpsc::channel::<Result<Bytes, Infallible>>(2);
                    opened.send((id, sender)).await.unwrap();
                    (
                        [(http::header::CONTENT_TYPE, "text/event-stream")],
                        Body::from_stream(ReceiverStream::new(body)),
                    )
                        .into_response()
                } else {
                    assert_eq!(msg.pointer("/params/name"), Some(&json!("head")));
                    Json(reply(id)).into_response()
                }
            }),
        );
        let (mut client, server) = test_endpoint(app).await;
        let (mut stdin, input) = tokio::io::duplex(256);
        let (output, mut stdout) = tokio::io::duplex(32);
        let proxy = tokio::spawn(async move {
            proxy_lines_with(&mut client, BufReader::new(input), &mut stdout, None)
                .await
                .unwrap();
        });
        tokio::time::timeout(Duration::from_secs(10), async {
            let mut output = BufReader::new(output).lines();
            stdin.write_all(input_lines(&[tools_call(7, "slow.rs")]).as_bytes()).await.unwrap();
            let (id, slow) = streams.recv().await.unwrap();
            assert_eq!(id, 7);

            let mut string_id = tools_call(7, "also-slow.rs");
            string_id["id"] = json!("7");
            stdin.write_all(input_lines(&[string_id]).as_bytes()).await.unwrap();
            let (id, live) = streams.recv().await.unwrap();
            assert_eq!(id, "7");
            let progress = |token: &str| json!({
                "jsonrpc": "2.0", "method": "notifications/progress",
                "params": {"progressToken": token, "progress": 1, "message": "x".repeat(1024)}
            });
            let (slow_note, live_note) = (progress("slow"), progress("live"));
            let head = |id| json!({"jsonrpc":"2.0", "id":id, "method":"tools/call", "params":{"name":"head"}});
            send_event(&slow, &slow_note).await;
            send_event(&live, &live_note).await;
            stdin.write_all(input_lines(&[head(8)]).as_bytes()).await.unwrap();
            let frames = [next_frame(&mut output).await, next_frame(&mut output).await, next_frame(&mut output).await];
            for expected in [slow_note, live_note, reply(json!(8))] {
                assert!(frames.contains(&expected), "{frames:?}");
            }

            stdin.write_all(input_lines(&[json!({
                "jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": 7}
            }), head(9)]).as_bytes()).await.unwrap();
            assert_eq!(next_frame(&mut output).await, reply(json!(9)));
            slow.closed().await;
            assert!(!live.is_closed());
            stdin.shutdown().await.unwrap();
            send_event(&live, &reply(json!("7"))).await;
            drop(live);
            assert_eq!(next_frame(&mut output).await, reply(json!("7")));
            assert!(output.next_line().await.unwrap().is_none());
            proxy.await.unwrap();
        }).await.unwrap();
        server.abort();
    }

    #[tokio::test]
    async fn https_custom_ca_bearer_and_session_id_round_trip() {
        let pki = pki();
        let (dir, ca_path) = write_ca(&pki.ca_pem, "session");
        let initialize_reply = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "result": { "protocolVersion": "2025-03-26", "capabilities": {}, "serverInfo": { "name": "sace-server", "version": env!("CARGO_PKG_VERSION") } }
        });
        let (port, script) = start(
            Some(pki.acceptor.clone()),
            vec![
                Reply::json(200, &initialize_reply).with_header("mcp-session-id", "sess-42"),
                Reply::status(202),
                Reply::sse(&json!({ "jsonrpc": "2.0", "id": 2, "result": { "tools": [] } })),
            ],
        )
        .await;
        let cfg = config(
            format!("https://127.0.0.1:{port}/v1/repos/worth/mcp"),
            Some(ca_path),
            0,
        );
        let mut client = HttpMcpClient::new(&cfg).unwrap();
        let input = concat!(
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"t","version":"0"}}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
            "\n\n",
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#,
            "\n",
        );
        let mut output = Vec::new();
        proxy_lines(&mut client, input.as_bytes(), &mut output)
            .await
            .unwrap();

        let replies = output_lines(&output);
        assert_eq!(
            replies,
            vec![
                initialize_reply,
                json!({ "jsonrpc": "2.0", "id": 2, "result": { "tools": [] } })
            ]
        );
        assert_eq!(client.session_id(), Some("sess-42"));

        let seen = script.seen();
        assert_eq!(seen.len(), 3, "initialize, notification, tools/list");
        for request in &seen {
            assert_eq!(request.method, "POST");
            assert_eq!(request.path, "/v1/repos/worth/mcp");
            assert_eq!(request.header("authorization"), Some("Bearer tok-19"));
            assert_eq!(request.header("content-type"), Some("application/json"));
            assert_eq!(
                request.header("host"),
                Some(format!("127.0.0.1:{port}").as_str())
            );
            assert!(request.header(IDEMPOTENCY_KEY).is_none());
        }
        assert_eq!(seen[0].header(MCP_SESSION_ID), None);
        assert_eq!(seen[0].json()["method"], "initialize");
        assert_eq!(seen[1].header(MCP_SESSION_ID), Some("sess-42"));
        assert_eq!(seen[2].header(MCP_SESSION_ID), Some("sess-42"));
        assert_eq!(seen[2].header(MCP_PROTOCOL_VERSION), Some("2025-03-26"));
        assert_eq!(seen[2].json()["method"], "tools/list");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn https_rejects_a_server_not_signed_by_the_configured_ca() {
        let server_pki = pki();
        let other_pki = pki();
        let (dir, other_ca) = write_ca(&other_pki.ca_pem, "wrong-ca");
        let (port, script) = start(Some(server_pki.acceptor.clone()), vec![]).await;
        let cfg = config(format!("https://127.0.0.1:{port}/mcp"), Some(other_ca), 3);
        let mut client = HttpMcpClient::new(&cfg).unwrap();
        let error = client
            .send(&json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize" }))
            .await
            .unwrap_err();
        assert!(matches!(error, ProxyError::Tls(_)), "{error}");
        assert!(
            script.seen().is_empty(),
            "no request may reach an unverified server"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn https_without_a_ca_bundle_is_refused_and_tokens_are_redacted() {
        let cfg = config(
            "https://sace.example:8443/v1/repos/worth/mcp".to_string(),
            None,
            0,
        );
        assert!(matches!(HttpMcpClient::new(&cfg), Err(ProxyError::Tls(_))));
        assert!(!format!("{cfg:?}").contains("tok-19"));
        let client =
            HttpMcpClient::new(&config("http://127.0.0.1:1/mcp".to_string(), None, 0)).unwrap();
        assert!(!format!("{client:?}").contains("tok-19"));
    }

    #[tokio::test]
    async fn retries_503_429_and_in_flight_409_reusing_the_exact_same_idempotency_key() {
        let ok = json!({ "jsonrpc": "2.0", "id": 7, "result": { "content": [] } });
        let in_flight = json!({ "jsonrpc": "2.0", "id": 7, "error": { "code": -32009, "message": "still executing" } });
        let (port, script) = start(
            None,
            vec![
                Reply::status(503).with_header("content-type", "text/plain"),
                Reply::status(429).with_header("retry-after", "0"),
                Reply::json(409, &in_flight),
                Reply::json(200, &ok),
            ],
        )
        .await;
        let cfg = config(
            format!("http://127.0.0.1:{port}/v1/repos/worth/mcp"),
            None,
            3,
        );
        let mut client = HttpMcpClient::new(&cfg).unwrap();
        let call = tools_call(7, "crates/sace-server/src/proxy.rs");
        assert_eq!(client.send(&call).await.unwrap(), vec![ok]);

        let seen = script.seen();
        assert_eq!(seen.len(), 4, "503 -> 429 -> 409 -> 200");
        let expected = idempotency_key(None, &call).unwrap();
        assert!(expected.starts_with("sace-") && expected.len() == 5 + 64);
        for request in &seen {
            assert_eq!(request.header(IDEMPOTENCY_KEY), Some(expected.as_str()));
            assert_eq!(request.json(), call);
        }
    }

    #[tokio::test]
    async fn retries_are_bounded_and_exhaustion_becomes_a_json_rpc_error() {
        let (port, script) = start(
            None,
            vec![Reply::status(502), Reply::status(503), Reply::status(503)],
        )
        .await;
        let cfg = config(format!("http://127.0.0.1:{port}/mcp"), None, 1);
        let mut client = HttpMcpClient::new(&cfg).unwrap();
        let input = format!("{}\n", tools_call(9, "a.rs"));
        let mut output = Vec::new();
        proxy_lines(&mut client, input.as_bytes(), &mut output)
            .await
            .unwrap();
        let replies = output_lines(&output);
        assert_eq!(replies.len(), 1);
        assert_eq!(replies[0]["id"], 9);
        assert_eq!(replies[0]["error"]["code"], UPSTREAM_ERROR_CODE);
        assert!(
            replies[0]["error"]["message"]
                .as_str()
                .unwrap()
                .contains("503")
        );
        assert_eq!(script.seen().len(), 2, "one attempt + max_retries=1");
    }

    #[tokio::test]
    async fn http_level_rpc_refusal_uses_the_originating_request_id() {
        let refusal = json!({
            "jsonrpc": "2.0", "id": null,
            "error": { "code": rpc_code::UNAUTHORIZED, "message": "unauthorized" }
        });
        let (port, _) = start(None, vec![Reply::json(401, &refusal)]).await;
        let mut client =
            HttpMcpClient::new(&config(format!("http://127.0.0.1:{port}/mcp"), None, 0)).unwrap();
        let mut request = tools_call(1, "a.rs");
        request["id"] = json!("01");
        let input = input_lines(&[request]);
        let mut output = Vec::new();
        proxy_lines(&mut client, input.as_bytes(), &mut output)
            .await
            .unwrap();
        let mut expected = refusal;
        expected["id"] = json!("01");
        assert_eq!(output_lines(&output), [expected]);
    }

    #[tokio::test]
    async fn transport_errors_are_retried_then_reported() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let cfg = config(format!("http://127.0.0.1:{port}/mcp"), None, 2);
        let mut client = HttpMcpClient::new(&cfg).unwrap();
        let error = client.send(&tools_call(1, "a.rs")).await.unwrap_err();
        assert!(error.is_transient(), "{error}");
    }

    #[tokio::test]
    async fn malformed_lines_get_a_parse_error_and_notifications_get_no_reply() {
        let (port, _script) = start(None, vec![Reply::status(202)]).await;
        let mut client =
            HttpMcpClient::new(&config(format!("http://127.0.0.1:{port}/mcp"), None, 0)).unwrap();
        let input = "{not json\n{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n";
        let mut output = Vec::new();
        proxy_lines(&mut client, input.as_bytes(), &mut output)
            .await
            .unwrap();
        let replies = output_lines(&output);
        assert_eq!(replies.len(), 1);
        assert_eq!(replies[0]["id"], Value::Null);
        assert_eq!(replies[0]["error"]["code"], -32700);
    }

    #[test]
    fn idempotency_keys_are_deterministic_and_only_on_tools_call() {
        let call = tools_call(3, "a.rs");
        let key = idempotency_key(Some("s1"), &call).unwrap();
        assert_eq!(
            idempotency_key(Some("s1"), &call.clone()),
            Some(key.clone())
        );
        assert_ne!(idempotency_key(Some("s2"), &call), Some(key.clone()));
        assert_ne!(
            idempotency_key(Some("s1"), &tools_call(4, "a.rs")),
            Some(key.clone())
        );
        assert_ne!(
            idempotency_key(Some("s1"), &tools_call(3, "b.rs")),
            Some(key)
        );
        let list = json!({ "jsonrpc": "2.0", "id": 3, "method": "tools/list" });
        assert_eq!(idempotency_key(Some("s1"), &list), None);
        let no_id = json!({ "jsonrpc": "2.0", "method": "tools/call", "params": {} });
        assert_eq!(idempotency_key(Some("s1"), &no_id), None);
    }

    #[test]
    fn endpoints_parse_and_resolve_only_on_the_same_origin() {
        let https = Endpoint::parse("https://host:8443/v1/repos/worth/mcp").unwrap();
        assert!(https.tls);
        assert_eq!((https.host.as_str(), https.port), ("host", 8443));
        assert_eq!(https.path_and_query, "/v1/repos/worth/mcp");
        let http = Endpoint::parse("http://localhost").unwrap();
        assert_eq!((http.port, http.path_and_query.as_str()), (80, "/"));
        assert_eq!(Endpoint::parse("https://h/x").unwrap().port, 443);
        assert!(Endpoint::parse("ftp://h/x").is_err());
        assert!(Endpoint::parse("https://user:pw@h/x").is_err());

        let relative = https.resolve("/v1/repos/worth/tx/5/delta").unwrap();
        assert_eq!(
            relative.url(),
            "https://host:8443/v1/repos/worth/tx/5/delta"
        );
        let absolute = https
            .resolve("https://host:8443/v1/repos/worth/tx/6/delta")
            .unwrap();
        assert_eq!(absolute.path_and_query, "/v1/repos/worth/tx/6/delta");
        assert!(
            https
                .resolve("https://evil:8443/v1/repos/worth/tx/6/delta")
                .is_err()
        );
        assert!(
            https
                .resolve("http://host:8443/v1/repos/worth/tx/6/delta")
                .is_err()
        );
    }

    #[test]
    fn event_streams_yield_every_data_message() {
        let body = b"event: message\r\ndata: {\"id\":1}\r\n\r\n: keep-alive\n\nid: 7\ndata: {\"id\":\ndata: 2}\n";
        assert_eq!(
            parse_event_stream(body).unwrap(),
            vec![json!({ "id": 1 }), json!({ "id": 2 })]
        );
    }

    #[test]
    fn sse_decoder_reassembles_events_split_at_every_byte() {
        let body = "event: message\r\ndata: {\"msg\":\"caf\u{e9} \u{1f980}\"}\r\n\r\n: keepalive\n\n\
                    event: message\ndata: {\"id\":\ndata: 2}\n\ndata: {\"id\":3}";
        let mut decoder = SseDecoder::default();
        let mut messages = Vec::new();
        for byte in body.as_bytes() {
            messages.extend(decoder.push(std::slice::from_ref(byte)).unwrap());
        }
        assert_eq!(
            messages.len(),
            2,
            "the unterminated last event waits for EOF"
        );
        messages.extend(decoder.finish().unwrap());
        assert_eq!(
            messages,
            vec![
                json!({ "msg": "caf\u{e9} \u{1f980}" }),
                json!({ "id": 2 }),
                json!({ "id": 3 })
            ]
        );
        assert_eq!(messages, parse_event_stream(body.as_bytes()).unwrap());
    }

    #[tokio::test]
    async fn streamed_progress_is_forwarded_and_streamed_overload_is_retried_with_the_same_key() {
        let progress = json!({ "jsonrpc": "2.0", "method": "notifications/progress",
                               "params": { "progressToken": "p", "progress": 1 } });
        let overloaded = json!({ "jsonrpc": "2.0", "id": 7, "error": { "code": -32029,
            "message": "overloaded", "data": { "retry_after_secs": 0 } } });
        let ok = json!({ "jsonrpc": "2.0", "id": 7, "result": { "content": [] } });
        let stream = |events: &[&Value]| Reply {
            status: 200,
            headers: vec![("content-type", "text/event-stream".to_string())],
            body: events.iter().fold(String::new(), |mut body, e| {
                body.push_str(": keepalive\n\nevent: message\ndata: ");
                body.push_str(&e.to_string());
                body.push_str("\n\n");
                body
            }),
        };
        let (port, script) = start(
            None,
            vec![stream(&[&progress, &overloaded]), stream(&[&progress, &ok])],
        )
        .await;
        let mut client =
            HttpMcpClient::new(&config(format!("http://127.0.0.1:{port}/mcp"), None, 2)).unwrap();
        let mut call = tools_call(7, "a.rs");
        call["params"]["_meta"] = json!({ "progressToken": "p" });
        let input = format!("{call}\n");
        let mut output = Vec::new();
        proxy_lines(&mut client, input.as_bytes(), &mut output)
            .await
            .unwrap();
        assert_eq!(
            output_lines(&output),
            vec![progress.clone(), progress, ok],
            "progress from both attempts, then only the final success"
        );
        let seen = script.seen();
        assert_eq!(seen.len(), 2, "the streamed overload was retried once");
        let key = idempotency_key(None, &call).unwrap();
        for request in &seen {
            assert_eq!(request.header(IDEMPOTENCY_KEY), Some(key.as_str()));
            assert_eq!(
                request.header("accept"),
                Some("application/json, text/event-stream")
            );
            assert_eq!(
                request.json(),
                call,
                "`_meta.progressToken` forwarded verbatim"
            );
        }
    }

    #[tokio::test]
    async fn upstream_json_rpc_refusals_are_forwarded_verbatim_and_not_retried() {
        let refusal = json!({ "jsonrpc": "2.0", "id": 4, "error": { "code": -32009, "message": "`Idempotency-Key` was already used for a different request" } });
        let gone = json!({ "jsonrpc": "2.0", "id": 5, "error": { "code": -32002, "message": "session not found" } });
        let (port, script) = start(
            None,
            vec![Reply::json(422, &refusal), Reply::json(404, &gone)],
        )
        .await;
        let mut client =
            HttpMcpClient::new(&config(format!("http://127.0.0.1:{port}/mcp"), None, 3)).unwrap();
        assert_eq!(
            client.send(&tools_call(4, "a.rs")).await.unwrap(),
            vec![refusal]
        );
        let list = json!({ "jsonrpc": "2.0", "id": 5, "method": "tools/list" });
        assert_eq!(client.send(&list).await.unwrap(), vec![gone]);
        assert_eq!(script.seen().len(), 2, "422 and 404 are final");
    }

    fn sha256_of(text: &str) -> String {
        lower_hex(&Sha256::digest(text.as_bytes()))
    }

    #[tokio::test]
    async fn fetch_and_apply_delta_downloads_and_applies_a_bundle_over_https() {
        let pki = pki();
        let (dir, ca_path) = write_ca(&pki.ca_pem, "delta");
        let checkout = dir.join("checkout");
        std::fs::create_dir_all(checkout.join("src")).unwrap();
        std::fs::write(checkout.join("src/old.rs"), "fn old() {}\n").unwrap();
        std::fs::write(checkout.join("src/keep.rs"), "fn keep() {}\n").unwrap();
        let content = "pub fn proxied() -> u32 {\n    19\n}\n";
        let bundle = DeltaBundle::new(
            "snap-base",
            "snap-target",
            vec![DeltaFile {
                path: "src/new.rs".to_string(),
                sha256: sha256_of(content),
                content: content.to_string(),
            }],
            vec!["src/old.rs".to_string(), "src/never-existed.rs".to_string()],
        );
        let (port, script) = start(
            Some(pki.acceptor.clone()),
            vec![
                Reply::status(503),
                Reply::json(200, &serde_json::to_value(&bundle).unwrap()),
            ],
        )
        .await;
        let cfg = config(
            format!("https://127.0.0.1:{port}/v1/repos/worth/mcp"),
            Some(ca_path),
            2,
        );
        let report = fetch_and_apply_delta(&cfg, "/v1/repos/worth/tx/5/delta", &checkout)
            .await
            .unwrap();
        assert_eq!(
            report,
            ApplyDeltaReport {
                etag: bundle.etag.clone(),
                files_written: 1,
                files_deleted: 1,
                files_already_absent: 1,
                bytes_written: u64::try_from(content.len()).unwrap(),
            }
        );
        assert_eq!(
            std::fs::read_to_string(checkout.join("src/new.rs")).unwrap(),
            content
        );
        assert!(!checkout.join("src/old.rs").exists());
        assert_eq!(
            std::fs::read_to_string(checkout.join("src/keep.rs")).unwrap(),
            "fn keep() {}\n"
        );

        let seen = script.seen();
        assert_eq!(seen.len(), 2, "503 retried once");
        for request in &seen {
            assert_eq!(request.method, "GET");
            assert_eq!(request.path, "/v1/repos/worth/tx/5/delta");
            assert_eq!(request.header("authorization"), Some("Bearer tok-19"));
            assert_eq!(request.header("accept"), Some("application/json"));
            assert!(request.header(IDEMPOTENCY_KEY).is_none());
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn fetch_and_apply_delta_rejects_a_tampered_bundle_before_touching_disk() {
        let dir = scratch_dir("tampered");
        let mut bundle = DeltaBundle::new(
            "a",
            "b",
            vec![DeltaFile {
                path: "src/x.rs".to_string(),
                sha256: sha256_of("fn x() {}\n"),
                content: "fn x() {}\n".to_string(),
            }],
            Vec::new(),
        );
        bundle.files_written[0].content = "fn evil() {}\n".to_string();
        let (port, _script) = start(
            None,
            vec![Reply::json(200, &serde_json::to_value(&bundle).unwrap())],
        )
        .await;
        let cfg = config(
            format!("http://127.0.0.1:{port}/v1/repos/worth/mcp"),
            None,
            0,
        );
        let error = fetch_and_apply_delta(&cfg, "/v1/repos/worth/tx/9/delta", &dir)
            .await
            .unwrap_err();
        assert!(matches!(error, ProxyError::Delta(_)), "{error}");
        assert!(!dir.join("src/x.rs").exists());
        let other_origin = fetch_and_apply_delta(&cfg, "http://elsewhere:1/v1/x", &dir).await;
        assert!(matches!(other_origin, Err(ProxyError::InvalidUrl { .. })));
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn initialize_request(id: u64) -> Value {
        json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-03-26",
                "capabilities": {},
                "clientInfo": { "name": "t", "version": "0" }
            }
        })
    }

    /// A `sace-server` `initialize` reply for this build (same version and SACE protocol).
    fn initialize_reply(id: Value) -> Value {
        let mut reply = json!({
            "jsonrpc": "2.0",
            "result": {
                "protocolVersion": "2025-03-26",
                "capabilities": {},
                "serverInfo": { "name": "sace-server", "version": env!("CARGO_PKG_VERSION") },
                "_meta": { (META_SACE_PROTOCOL): SACE_PROTOCOL_VERSION }
            }
        });
        reply["id"] = id;
        reply
    }

    fn initialized() -> Value {
        json!({ "jsonrpc": "2.0", "method": "notifications/initialized" })
    }

    fn session_not_found(id: u64) -> Value {
        json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": rpc_code::SESSION_NOT_FOUND, "message": "session not found" }
        })
    }

    fn input_lines(messages: &[Value]) -> String {
        let mut input = String::new();
        for message in messages {
            input.push_str(&message.to_string());
            input.push('\n');
        }
        input
    }

    #[test]
    fn server_compat_requires_the_same_protocol_and_minor_version() {
        let ours = env!("CARGO_PKG_VERSION");
        let (major, minor) = major_minor(ours).unwrap();
        let reply = |version: &str, protocol: Option<u64>| {
            let mut result = json!({ "serverInfo": { "name": "sace-server", "version": version } });
            if let Some(protocol) = protocol {
                result["_meta"] = json!({ (META_SACE_PROTOCOL): protocol });
            }
            vec![json!({ "jsonrpc": "2.0", "id": 1, "result": result })]
        };
        let same = Some(SACE_PROTOCOL_VERSION);
        assert!(check_server_compat(&reply(ours, same)).is_ok());
        let patch = format!("{major}.{minor}.999");
        assert!(
            check_server_compat(&reply(&patch, same)).is_ok(),
            "a patch-level difference is compatible"
        );
        assert!(
            check_server_compat(&reply(ours, None)).is_ok(),
            "a server too old to report its protocol is judged by version"
        );
        let next_minor = format!("{major}.{}.0", minor + 1);
        let error = check_server_compat(&reply(&next_minor, same)).unwrap_err();
        assert!(error.contains("version mismatch"), "{error}");
        assert!(
            error.contains(ours) && error.contains(&next_minor),
            "{error}"
        );
        assert!(error.contains("restart your MCP client"), "{error}");
        let next_major = format!("{}.{minor}.0", major + 1);
        assert!(check_server_compat(&reply(&next_major, same)).is_err());
        let other_protocol = SACE_PROTOCOL_VERSION + 1;
        let error = check_server_compat(&reply(ours, Some(other_protocol))).unwrap_err();
        assert!(
            error.contains(&format!("protocol {other_protocol}")),
            "{error}"
        );

        let refusal =
            json!({ "jsonrpc": "2.0", "id": 1, "error": { "code": -32600, "message": "no" } });
        assert!(
            check_server_compat(&[refusal]).is_ok(),
            "refusals are not checked"
        );
        let other = json!({ "jsonrpc": "2.0", "id": 1,
                            "result": { "serverInfo": { "name": "other", "version": "9.9.9" } } });
        assert!(
            check_server_compat(&[other]).is_ok(),
            "other servers are not checked"
        );
    }

    #[tokio::test]
    async fn a_version_mismatch_fails_initialize_fast_and_refuses_later_requests() {
        let mut stale = initialize_reply(json!(1));
        stale["result"]["serverInfo"]["version"] = json!("999.0.0");
        let (port, script) = start(
            None,
            vec![Reply::json(200, &stale).with_header("mcp-session-id", "sess-1")],
        )
        .await;
        let mut client =
            HttpMcpClient::new(&config(format!("http://127.0.0.1:{port}/mcp"), None, 0)).unwrap();
        let input = input_lines(&[initialize_request(1), initialized(), tools_call(2, "a.rs")]);
        let mut output = Vec::new();
        tokio::time::timeout(
            Duration::from_secs(10),
            proxy_lines(&mut client, input.as_bytes(), &mut output),
        )
        .await
        .unwrap()
        .unwrap();

        let replies = output_lines(&output);
        assert_eq!(replies.len(), 2, "{replies:?}");
        for (reply, id) in replies.iter().zip([1, 2]) {
            assert_eq!(reply["id"], id);
            assert_eq!(reply["error"]["code"], rpc_code::PROXY_VERSION_MISMATCH);
            let message = reply["error"]["message"].as_str().unwrap();
            assert!(message.contains("version mismatch"), "{message}");
            assert!(message.contains("restart your MCP client"), "{message}");
        }
        assert_eq!(
            script.seen().len(),
            1,
            "nothing is sent upstream after a mismatched initialize"
        );
    }

    #[test]
    fn the_default_call_deadline_outlasts_the_longest_run_tests() {
        let longest = Duration::from_millis(sace_mcp::test_runner::HARD_MAX_TIMEOUT_MS);
        assert!(DEFAULT_CALL_TIMEOUT > longest);
    }

    #[tokio::test]
    async fn a_call_with_neither_reply_nor_progress_hits_the_call_deadline() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let silent = tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((tcp, _)) = listener.accept().await {
                held.push(tcp);
            }
        });
        let mut client =
            HttpMcpClient::new(&config(format!("http://127.0.0.1:{port}/mcp"), None, 0)).unwrap();
        let input = input_lines(&[tools_call(5, "a.rs")]);
        let mut output = Vec::new();
        let deadline = Some(Duration::from_millis(200));
        tokio::time::timeout(
            Duration::from_secs(10),
            proxy_lines_with(&mut client, input.as_bytes(), &mut output, deadline),
        )
        .await
        .unwrap()
        .unwrap();
        silent.abort();

        let replies = output_lines(&output);
        assert_eq!(replies.len(), 1, "{replies:?}");
        assert_eq!(replies[0]["id"], 5);
        assert_eq!(replies[0]["error"]["code"], rpc_code::PROXY_CALL_TIMEOUT);
        let message = replies[0]["error"]["message"].as_str().unwrap();
        assert!(message.contains("200ms"), "{message}");
    }

    #[tokio::test]
    async fn restored_session_is_reused_without_a_new_initialize() {
        let call = tools_call(2, "a.rs");
        let ok = json!({ "jsonrpc": "2.0", "id": 2, "result": { "content": [] } });
        let (port, script) = start(None, vec![Reply::json(200, &ok)]).await;
        let mut client =
            HttpMcpClient::new(&config(format!("http://127.0.0.1:{port}/mcp"), None, 0)).unwrap();
        assert_eq!(client.session_id(), None);
        assert_eq!(client.protocol_version(), None);
        client.restore_session("sess-saved".to_string(), Some("2025-03-26".to_string()));
        assert_eq!(client.session_id(), Some("sess-saved"));
        assert_eq!(client.protocol_version(), Some("2025-03-26"));
        assert_eq!(client.send(&call).await.unwrap(), vec![ok]);
        let seen = script.seen();
        assert_eq!(seen.len(), 1, "{seen:?}");
        assert_eq!(seen[0].json(), call);
        assert_eq!(seen[0].header(MCP_SESSION_ID), Some("sess-saved"));
        assert_eq!(seen[0].header(MCP_PROTOCOL_VERSION), Some("2025-03-26"));
        let key = idempotency_key(Some("sess-saved"), &call).unwrap();
        assert_eq!(seen[0].header(IDEMPOTENCY_KEY), Some(key.as_str()));
        client.restore_session("sess-next".to_string(), None);
        assert_eq!(client.session_id(), Some("sess-next"));
        assert_eq!(client.protocol_version(), None);
    }

    #[tokio::test]
    async fn session_not_found_reinitializes_with_the_cached_params_and_retries_once() {
        let call = tools_call(2, "a.rs");
        let ok = json!({ "jsonrpc": "2.0", "id": 2, "result": { "content": [] } });
        let (port, script) = start(
            None,
            vec![
                Reply::json(200, &initialize_reply(json!(1)))
                    .with_header("mcp-session-id", "sess-old"),
                Reply::status(202),
                Reply::json(404, &session_not_found(2)),
                Reply::json(200, &initialize_reply(json!(REINIT_REQUEST_ID)))
                    .with_header("mcp-session-id", "sess-new"),
                Reply::status(202),
                Reply::json(200, &ok),
            ],
        )
        .await;
        let mut client =
            HttpMcpClient::new(&config(format!("http://127.0.0.1:{port}/mcp"), None, 0)).unwrap();
        let input = input_lines(&[initialize_request(1), initialized(), call.clone()]);
        let mut output = Vec::new();
        proxy_lines(&mut client, input.as_bytes(), &mut output)
            .await
            .unwrap();

        assert_eq!(
            output_lines(&output),
            vec![initialize_reply(json!(1)), ok],
            "the client sees its own initialize reply and the retried call's result only"
        );
        assert_eq!(client.session_id(), Some("sess-new"));
        let seen = script.seen();
        assert_eq!(seen.len(), 6, "{seen:?}");
        assert_eq!(seen[2].header(MCP_SESSION_ID), Some("sess-old"));
        let replay = seen[3].json();
        assert_eq!(replay["method"], "initialize");
        assert_eq!(replay["id"], REINIT_REQUEST_ID);
        assert_eq!(replay["params"], initialize_request(1)["params"]);
        assert_eq!(seen[3].header(MCP_SESSION_ID), None);
        assert_eq!(seen[4].json(), initialized());
        assert_eq!(seen[4].header(MCP_SESSION_ID), Some("sess-new"));
        assert_eq!(seen[5].json(), call);
        assert_eq!(seen[5].header(MCP_SESSION_ID), Some("sess-new"));
        let old_key = idempotency_key(Some("sess-old"), &call).unwrap();
        let new_key = idempotency_key(Some("sess-new"), &call).unwrap();
        assert_ne!(old_key, new_key);
        assert_eq!(seen[2].header(IDEMPOTENCY_KEY), Some(old_key.as_str()));
        assert_eq!(seen[5].header(IDEMPOTENCY_KEY), Some(new_key.as_str()));
    }

    #[tokio::test]
    async fn concurrent_stale_replies_share_one_upstream_reinitialization() {
        use axum::{Json, Router, response::IntoResponse as _, routing::post};
        use http::{HeaderMap, StatusCode};
        use tokio::sync::Barrier;

        let reinitializations = Arc::new(AtomicU64::new(0));
        let count = Arc::clone(&reinitializations);
        let stale_barrier = Arc::new(Barrier::new(2));
        let app = Router::new().route(
            "/mcp",
            post(
                move |headers: HeaderMap, Json(msg): Json<Value>| async move {
                    let method = msg["method"].as_str().unwrap();
                    let session = headers
                        .get(MCP_SESSION_ID)
                        .and_then(|value| value.to_str().ok());
                    if method == "initialize" {
                        let session = if msg["id"] == REINIT_REQUEST_ID {
                            count.fetch_add(1, Ordering::Relaxed);
                            "new"
                        } else {
                            "old"
                        };
                        (
                            [(MCP_SESSION_ID, session)],
                            Json(initialize_reply(msg["id"].clone())),
                        )
                            .into_response()
                    } else if method == "notifications/initialized" {
                        assert!(session.is_some());
                        StatusCode::ACCEPTED.into_response()
                    } else if session == Some("old") {
                        stale_barrier.wait().await;
                        (
                            StatusCode::NOT_FOUND,
                            Json(session_not_found(msg["id"].as_u64().unwrap())),
                        )
                            .into_response()
                    } else {
                        assert_eq!(session, Some("new"));
                        Json(reply(msg["id"].clone())).into_response()
                    }
                },
            ),
        );
        let (mut client, server) = test_endpoint(app).await;
        let input = input_lines(&[
            initialize_request(1),
            initialized(),
            tools_call(2, "x.rs"),
            tools_call(3, "y.rs"),
        ]);
        let mut output = Vec::new();
        tokio::time::timeout(
            Duration::from_secs(10),
            proxy_lines(&mut client, input.as_bytes(), &mut output),
        )
        .await
        .unwrap()
        .unwrap();
        server.abort();
        assert_eq!(reinitializations.load(Ordering::Relaxed), 1);
        assert_eq!(client.session_id(), Some("new"));
        let mut replies = output_lines(&output);
        replies.sort_by_key(|reply| reply["id"].as_u64().unwrap());
        assert_eq!(
            replies,
            [initialize_reply(json!(1)), reply(json!(2)), reply(json!(3))]
        );
    }

    #[tokio::test]
    async fn session_not_found_is_forwarded_without_a_cached_initialize_or_after_one_retry() {
        let (port, script) = start(None, vec![Reply::json(404, &session_not_found(2))]).await;
        let mut client =
            HttpMcpClient::new(&config(format!("http://127.0.0.1:{port}/mcp"), None, 0)).unwrap();
        let input = input_lines(&[tools_call(2, "a.rs")]);
        let mut output = Vec::new();
        proxy_lines(&mut client, input.as_bytes(), &mut output)
            .await
            .unwrap();
        assert_eq!(output_lines(&output), vec![session_not_found(2)]);
        assert_eq!(script.seen().len(), 1, "no initialize to replay");

        let (port, script) = start(
            None,
            vec![
                Reply::json(200, &initialize_reply(json!(1)))
                    .with_header("mcp-session-id", "sess-a"),
                Reply::status(202),
                Reply::json(404, &session_not_found(2)),
                Reply::json(200, &initialize_reply(json!(REINIT_REQUEST_ID)))
                    .with_header("mcp-session-id", "sess-b"),
                Reply::status(202),
                Reply::json(404, &session_not_found(2)),
            ],
        )
        .await;
        let mut client =
            HttpMcpClient::new(&config(format!("http://127.0.0.1:{port}/mcp"), None, 0)).unwrap();
        let input = input_lines(&[initialize_request(1), initialized(), tools_call(2, "a.rs")]);
        let mut output = Vec::new();
        proxy_lines(&mut client, input.as_bytes(), &mut output)
            .await
            .unwrap();
        assert_eq!(
            output_lines(&output),
            vec![initialize_reply(json!(1)), session_not_found(2)]
        );
        assert_eq!(
            script.seen().len(),
            6,
            "one re-initialize and one retry, no loop"
        );
    }
}
