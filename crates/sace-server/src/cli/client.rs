//! The one HTTP client every `sace` subcommand uses to reach a SACE daemon (#251).
//!
//! [`LocalDaemonClient`] owns daemon discovery (`SACE_LOCAL_BIND`, else `127.0.0.1:8442`), token
//! resolution (`--token`, `$SACE_TOKEN`, `--token-file`, `~/.sace/local-admin.token`), the JSON
//! request helpers, and the translation of transport, timeout and authentication failures into
//! one friendly message, so no subcommand prints a raw `connection refused (os error 111)`.
//! A `--url` / `--server` / invitation target goes through the same client and messages.

use super::Result;
use super::options::Options;
use crate::proxy::{HttpMcpClient, ProxyConfig, ProxyError};
use http::StatusCode;
use serde_json::Value;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Address of the managed local daemon when `SACE_LOCAL_BIND` is unset.
const DEFAULT_BIND: &str = "127.0.0.1:8442";
/// Overrides the managed local daemon's loopback address.
pub(super) const BIND_ENV: &str = "SACE_LOCAL_BIND";
/// Bearer token used when `--token` is not given.
pub(super) const TOKEN_ENV: &str = "SACE_TOKEN";
/// The local daemon's admin token, written by `sace up`.
const ADMIN_TOKEN_FILE: &str = "local-admin.token";
/// How long `sace status` waits for the local daemon before calling it unresponsive.
const PROBE_TIMEOUT: Duration = Duration::from_secs(2);
/// Prefix of every "the local daemon is not usable" message.
const NOT_CONNECTED: &str = "not connected to SACE";
/// Remedy appended to every local-daemon message.
const RUN_UP: &str = "run `sace up` in this repository first";

/// The managed local daemon's loopback address (`SACE_LOCAL_BIND`, else `127.0.0.1:8442`).
pub(crate) fn bind() -> Result<SocketAddr> {
    let addr = std::env::var(BIND_ENV).unwrap_or_else(|_| DEFAULT_BIND.into());
    let addr: SocketAddr = addr.parse()?;
    if !addr.ip().is_loopback() || addr.port() == 0 {
        return Err(format!("{BIND_ENV} must be a loopback address and a nonzero port").into());
    }
    Ok(addr)
}

/// `~/.sace/local-admin.token`.
pub(crate) fn admin_token_path(home: &Path) -> PathBuf {
    home.join(ADMIN_TOKEN_FILE)
}

/// The local daemon's admin token; a missing file means `sace up` has not run yet.
pub(crate) fn read_admin_token(home: &Path) -> Result<String> {
    match std::fs::read_to_string(admin_token_path(home)) {
        Ok(token) => non_empty(&token, "local-admin.token"),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            Err(format!("{NOT_CONNECTED} — {RUN_UP}").into())
        }
        Err(error) => Err(error.into()),
    }
}

/// The token stored in `path` (e.g. `--token-file`).
pub(crate) fn read_token_file(path: &Path) -> Result<String> {
    let token = std::fs::read_to_string(path)
        .map_err(|error| format!("cannot read the token file {}: {error}", path.display()))?;
    non_empty(&token, "the token file")
}

fn non_empty(token: &str, label: &str) -> Result<String> {
    let token = token.trim();
    if token.is_empty() {
        return Err(format!("{label} is empty").into());
    }
    Ok(token.to_string())
}

/// `explicit` (`--token`), else `$SACE_TOKEN`, else the local admin token.
fn resolve_token(home: &Path, explicit: Option<&str>) -> Result<String> {
    if let Some(token) = explicit {
        return non_empty(token, "--token");
    }
    match std::env::var(TOKEN_ENV) {
        Ok(token) if !token.trim().is_empty() => Ok(token.trim().to_string()),
        _ => read_admin_token(home).map_err(|_| {
            format!("{NOT_CONNECTED} — no token: pass --token, set {TOKEN_ENV} or {RUN_UP}").into()
        }),
    }
}

/// Where a command sends its requests: the local daemon (default) or `--url`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Remote<'a> {
    pub url: Option<&'a str>,
    pub token: Option<&'a str>,
    pub ca: Option<&'a str>,
}

/// Value options every remote-capable command accepts.
pub(super) const REMOTE_VALUES: [&str; 3] = ["url", "token", "ca"];

impl<'a> Remote<'a> {
    /// `--url` / `--token` / `--ca` of `options`; a `--url` must be `http(s)://`.
    pub(super) fn from_options(options: &Options<'a>) -> Result<Self> {
        let url = options.value("url");
        if let Some(url) = url
            && !(url.starts_with("http://") || url.starts_with("https://"))
        {
            return Err("--url must start with http:// or https://".into());
        }
        Ok(Self {
            url,
            token: options.value("token"),
            ca: options.value("ca"),
        })
    }
}

/// Which daemon a client talks to, for error messages.
#[derive(Debug, Clone)]
enum Target {
    /// The managed daemon on this machine.
    Local(SocketAddr),
    /// A `--url` / `--server` / invitation server.
    Remote(String),
}

/// A connection to one SACE daemon: the local one by default, or an explicit remote.
#[derive(Debug)]
pub(crate) struct LocalDaemonClient {
    http: HttpMcpClient,
    target: Target,
    /// What to fix when the server answers `401`.
    token_hint: &'static str,
}

impl LocalDaemonClient {
    /// The local daemon with its admin token, for the REST API under `/v1/repos`.
    pub(super) fn local(home: &Path) -> Result<Self> {
        Self::local_with_token(&read_admin_token(home)?, None)
    }

    /// The local daemon with `token`; `repo` selects that repository's MCP endpoint.
    pub(super) fn local_with_token(token: &str, repo: Option<&str>) -> Result<Self> {
        Self::at(bind()?, token, repo)
    }

    pub(super) fn at(addr: SocketAddr, token: &str, repo: Option<&str>) -> Result<Self> {
        let path = repo.map_or_else(
            || "/v1/repos".into(),
            |repo| format!("/v1/repos/{repo}/mcp"),
        );
        let http = HttpMcpClient::try_from(ProxyConfig {
            endpoint_url: format!("http://{addr}{path}"),
            bearer_token: token.trim().to_string(),
            ca_pem: None,
            max_retries: 0,
        })?;
        Ok(Self {
            http,
            target: Target::Local(addr),
            token_hint: "run `sace up` in this repository to refresh local-admin.token",
        })
    }

    /// `--url` (else the local daemon) with `--token`, `$SACE_TOKEN` or the local admin token.
    pub(super) fn connect(home: &Path, remote: &Remote<'_>) -> Result<Self> {
        let token = resolve_token(home, remote.token)?;
        let Some(url) = remote.url else {
            let mut client = Self::local_with_token(&token, None)?;
            if remote.token.is_some() {
                client.token_hint = "check --token or SACE_TOKEN";
            }
            return Ok(client);
        };
        let mut client = Self::remote(
            &format!("{}/v1/repos", url.trim_end_matches('/')),
            &token,
            remote.ca.map(PathBuf::from),
        )?;
        client.target = Target::Remote(url.trim_end_matches('/').to_string());
        Ok(client)
    }

    /// The server at `url` (an origin or an endpoint URL) with `token`; `ca` verifies HTTPS.
    pub(super) fn remote(url: &str, token: &str, ca: Option<PathBuf>) -> Result<Self> {
        let http = HttpMcpClient::try_from(ProxyConfig {
            endpoint_url: url.to_string(),
            bearer_token: token.trim().to_string(),
            ca_pem: ca,
            max_retries: 0,
        })?;
        Ok(Self {
            http,
            target: Target::Remote(url.to_string()),
            token_hint: "check --token or SACE_TOKEN",
        })
    }

    /// The HTTPS server at `url` whose leaf certificate has SHA-256 `fingerprint`.
    pub(super) fn pinned(url: &str, token: &str, fingerprint: [u8; 32]) -> Result<Self> {
        Ok(Self {
            http: HttpMcpClient::new_pinned(url, token.into(), fingerprint)?,
            target: Target::Remote(url.to_string()),
            token_hint: "ask for a new `sace share` invitation",
        })
    }

    /// Use `--token-file` as the remedy in a `401` message.
    pub(super) fn with_token_file_hint(mut self) -> Self {
        self.token_hint = "check --token-file";
        self
    }

    /// The underlying MCP client, for the long-running stdio bridge.
    pub(super) fn into_http(self) -> HttpMcpClient {
        self.http
    }

    /// The underlying MCP client, e.g. to restore a session saved by an earlier process.
    pub(super) fn http_mut(&mut self) -> &mut HttpMcpClient {
        &mut self.http
    }

    /// `GET path`; a non-2xx reply becomes `<status>: <error.message>`.
    pub(super) async fn get(&self, path: &str) -> Result<Value> {
        self.request(path, None).await
    }

    /// `POST body` to `path`; a non-2xx reply becomes `<status>: <error.message>`.
    pub(super) async fn post(&self, path: &str, body: &Value) -> Result<Value> {
        self.request(path, Some(body)).await
    }

    /// Like [`Self::post`], but `404 Not Found` (an older daemon without the route) is `None`.
    pub(super) async fn post_if_found(&self, path: &str, body: &Value) -> Result<Option<Value>> {
        match self.exchange(path, Some(body)).await? {
            (StatusCode::NOT_FOUND, _) => Ok(None),
            (status, reply) if status.is_success() => Ok(Some(reply)),
            (status, reply) => Err(refusal(status, &reply)),
        }
    }

    async fn request(&self, path: &str, body: Option<&Value>) -> Result<Value> {
        match self.exchange(path, body).await? {
            (status, reply) if status.is_success() => Ok(reply),
            (status, reply) => Err(refusal(status, &reply)),
        }
    }

    /// The repository listing (`GET /v1/repos`), failing fast if the daemon hangs.
    pub(super) async fn probe(&self) -> Result<Value> {
        self.probe_within(PROBE_TIMEOUT).await
    }

    async fn probe_within(&self, timeout: Duration) -> Result<Value> {
        tokio::time::timeout(timeout, self.get("/v1/repos"))
            .await
            .map_err(|_| self.unresponsive())?
    }

    /// Whether the daemon answers the repository listing within `timeout`.
    pub(super) async fn is_live(&self, timeout: Duration) -> bool {
        self.probe_within(timeout).await.is_ok()
    }

    /// `explicit` if registered, else the repository containing the current directory, else the
    /// only registered one.
    pub(super) async fn repo(&self, explicit: Option<&str>) -> Result<String> {
        let listing = self.get("/v1/repos").await?;
        Ok(super::select_repo(&listing, explicit)?.to_string())
    }

    /// `POST` one MCP JSON-RPC message (see [`HttpMcpClient::send`]).
    pub(super) async fn send(&mut self, message: &Value) -> Result<Vec<Value>> {
        let result = self.http.send(message).await;
        result.map_err(|error| self.translate(error))
    }

    /// One JSON exchange with every failure translated; a non-JSON refusal becomes a string body.
    async fn exchange(&self, path: &str, body: Option<&Value>) -> Result<(StatusCode, Value)> {
        let (status, reply) = match self.http.request_json(path, body).await {
            Ok(reply) => reply,
            Err(ProxyError::Status { status, body, .. }) => {
                (StatusCode::from_u16(status)?, Value::String(body))
            }
            Err(error) => return Err(self.translate(error)),
        };
        if status == StatusCode::UNAUTHORIZED {
            return Err(self.unauthorized());
        }
        Ok((status, reply))
    }

    fn translate(&self, error: ProxyError) -> Box<dyn std::error::Error + Send + Sync> {
        match error {
            ProxyError::Transport(detail) => self.unreachable(&detail),
            ProxyError::Status { status: 401, .. } => self.unauthorized(),
            error => error.into(),
        }
    }

    fn unreachable(&self, detail: &str) -> Box<dyn std::error::Error + Send + Sync> {
        let connecting = detail.starts_with("connect ");
        let handshake = detail.starts_with("tls handshake");
        match (&self.target, connecting) {
            (Target::Local(addr), true) => {
                format!("{NOT_CONNECTED} — local daemon is not running at {addr}; {RUN_UP}")
            }
            (Target::Local(addr), false) => {
                format!("{NOT_CONNECTED} — local daemon at {addr} dropped the connection; {RUN_UP}")
            }
            (Target::Remote(url), _) if handshake => format!(
                "cannot verify the SACE server at {url}: its TLS certificate does not match; \
                 check --ca or ask for a new invitation"
            ),
            (Target::Remote(url), true) => format!(
                "cannot reach the SACE server at {url}; check the address and that the server is \
                 running"
            ),
            (Target::Remote(url), false) => format!(
                "the SACE server at {url} dropped the connection; check the server log and retry"
            ),
        }
        .into()
    }

    fn unresponsive(&self) -> Box<dyn std::error::Error + Send + Sync> {
        match &self.target {
            Target::Local(addr) => {
                format!("{NOT_CONNECTED} — local daemon at {addr} did not respond; {RUN_UP}")
            }
            Target::Remote(url) => format!("the SACE server at {url} did not respond"),
        }
        .into()
    }

    fn unauthorized(&self) -> Box<dyn std::error::Error + Send + Sync> {
        let hint = self.token_hint;
        match &self.target {
            Target::Local(addr) => format!(
                "{NOT_CONNECTED} — the local daemon at {addr} rejected the token \
                 (401 Unauthorized); {hint}"
            ),
            Target::Remote(url) => {
                format!("the SACE server at {url} rejected the token (401 Unauthorized); {hint}")
            }
        }
        .into()
    }
}

/// `<status>: <error.message>` of a non-2xx reply.
fn refusal(status: StatusCode, reply: &Value) -> Box<dyn std::error::Error + Send + Sync> {
    let message = reply
        .pointer("/error/message")
        .and_then(Value::as_str)
        .or_else(|| reply.as_str().filter(|text| !text.trim().is_empty()))
        .unwrap_or("request failed");
    format!("{status}: {message}").into()
}

/// `POST` one MCP JSON-RPC message and stream `notifications/progress` frames to `notifications`
/// as they arrive (see [`HttpMcpClient::send_with_notifications`]).
pub(super) async fn send_with_notifications(
    client: &mut LocalDaemonClient,
    message: &Value,
    notifications: &tokio::sync::mpsc::UnboundedSender<Value>,
) -> Result<Vec<Value>> {
    let result = client
        .http
        .send_with_notifications(message, notifications)
        .await;
    result.map_err(|error| client.translate(error))
}

#[cfg(test)]
mod tests {
    use super::{LocalDaemonClient, Remote, Target, read_admin_token, resolve_token};
    use axum::Json;
    use axum::Router;
    use axum::routing::{get, post};
    use http::StatusCode;
    use serde_json::json;
    use std::net::SocketAddr;
    use std::time::Duration;

    type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

    /// A loopback address nothing listens on.
    fn dead_addr() -> std::io::Result<SocketAddr> {
        std::net::TcpListener::bind("127.0.0.1:0")?.local_addr()
    }

    /// Serve a stub daemon whose `/v1/repos` answers 401, `/v1/repos/boom` 500 and
    /// `/v1/repos/plain` a non-JSON 401.
    async fn stub_daemon() -> std::io::Result<SocketAddr> {
        let app = Router::new()
            .route(
                "/v1/repos",
                get(|| async {
                    (
                        StatusCode::UNAUTHORIZED,
                        Json(json!({ "error": { "message": "invalid token" } })),
                    )
                }),
            )
            .route(
                "/v1/repos/boom",
                post(|| async {
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(json!({ "error": { "message": "disk full" } })),
                    )
                }),
            )
            .route(
                "/v1/repos/plain",
                get(|| async { (StatusCode::UNAUTHORIZED, "nope") }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        tokio::spawn(async move { axum::serve(listener, app).await });
        Ok(addr)
    }

    fn assert_friendly(message: &str) {
        for raw in ["transport", "os error", "Connection refused", "connect 127"] {
            assert!(!message.contains(raw), "raw `{raw}` leaked: {message}");
        }
    }

    #[tokio::test]
    async fn refused_connection_says_the_local_daemon_is_not_running() -> TestResult {
        let addr = dead_addr()?;
        let client = LocalDaemonClient::at(addr, "tok", None)?;
        for error in [
            client.get("/v1/repos").await.err(),
            client.post("/v1/repos/new", &json!({})).await.err(),
            client
                .post_if_found("/v1/repos/x/git/pr", &json!({}))
                .await
                .err(),
            client.probe().await.err(),
            client.repo(None).await.err(),
        ] {
            let message = error.ok_or("expected a refused connection")?.to_string();
            assert_eq!(
                message,
                format!(
                    "not connected to SACE — local daemon is not running at {addr}; run `sace up` \
                     in this repository first"
                )
            );
            assert_friendly(&message);
        }
        assert!(!client.is_live(Duration::from_secs(1)).await);
        let mut mcp = LocalDaemonClient::at(addr, "tok", Some("demo"))?;
        let message = mcp
            .send(&json!({ "jsonrpc": "2.0", "id": 1, "method": "ping" }))
            .await
            .err()
            .ok_or("expected a refused connection")?
            .to_string();
        assert!(message.starts_with("not connected to SACE — local daemon is not running"));
        Ok(())
    }

    #[tokio::test]
    async fn refused_remote_names_the_server_without_raw_errors() -> TestResult {
        let url = format!("http://{}", dead_addr()?);
        let client = LocalDaemonClient::remote(&url, "tok", None)?;
        let message = client
            .get("/v1/repos")
            .await
            .err()
            .ok_or("expected a refused connection")?
            .to_string();
        assert_eq!(
            message,
            format!(
                "cannot reach the SACE server at {url}; check the address and that the server is \
                 running"
            )
        );
        assert_friendly(&message);
        Ok(())
    }

    #[tokio::test]
    async fn silent_daemon_is_reported_as_unresponsive() -> TestResult {
        // Accepts connections (kernel backlog) but never answers.
        let silent = std::net::TcpListener::bind("127.0.0.1:0")?;
        let addr = silent.local_addr()?;
        let client = LocalDaemonClient::at(addr, "tok", None)?;
        let message = client
            .probe_within(Duration::from_millis(200))
            .await
            .err()
            .ok_or("expected a timeout")?
            .to_string();
        assert_eq!(
            message,
            format!(
                "not connected to SACE — local daemon at {addr} did not respond; run `sace up` in \
                 this repository first"
            )
        );
        drop(silent);
        Ok(())
    }

    #[tokio::test]
    async fn unauthorized_and_refusals_are_translated() -> TestResult {
        let addr = stub_daemon().await?;
        let client = LocalDaemonClient::at(addr, "stale", None)?;
        let expected = format!(
            "not connected to SACE — the local daemon at {addr} rejected the token \
             (401 Unauthorized); run `sace up` in this repository to refresh local-admin.token"
        );
        for path in ["/v1/repos", "/v1/repos/plain"] {
            let message = client.get(path).await.err().ok_or("expected 401")?;
            assert_eq!(message.to_string(), expected, "{path}");
        }
        let message = client.post("/v1/repos/boom", &json!({})).await.err();
        assert_eq!(
            message.ok_or("expected 500")?.to_string(),
            "500 Internal Server Error: disk full"
        );
        assert_eq!(
            client
                .post_if_found("/v1/repos/missing", &json!({}))
                .await?,
            None
        );

        let url = format!("http://{addr}");
        let remote = LocalDaemonClient::remote(&url, "stale", None)?.with_token_file_hint();
        let message = remote.get("/v1/repos").await.err().ok_or("expected 401")?;
        assert_eq!(
            message.to_string(),
            format!(
                "the SACE server at {url} rejected the token (401 Unauthorized); check --token-file"
            )
        );
        Ok(())
    }

    #[test]
    fn missing_tokens_are_friendly_and_flags_win() -> TestResult {
        let home = std::env::temp_dir().join(format!("sace-client-{}", std::process::id()));
        let message = read_admin_token(&home)
            .err()
            .ok_or("expected a missing token")?;
        assert_eq!(
            message.to_string(),
            "not connected to SACE — run `sace up` in this repository first"
        );
        assert_eq!(resolve_token(&home, Some(" tok \n"))?, "tok");
        assert!(resolve_token(&home, Some("  ")).is_err());
        Ok(())
    }

    #[test]
    fn remote_option_targets_the_url_origin() -> TestResult {
        let home = std::env::temp_dir();
        let remote = Remote {
            url: Some("http://127.0.0.1:9/"),
            token: Some("tok"),
            ca: None,
        };
        let client = LocalDaemonClient::connect(&home, &remote)?;
        assert!(matches!(&client.target, Target::Remote(url) if url == "http://127.0.0.1:9"));
        Ok(())
    }
}
