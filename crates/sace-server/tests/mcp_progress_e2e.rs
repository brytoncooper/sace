//! MCP Streamable HTTP `notifications/progress` over a real TCP listener (issue #64): a slow
//! `tools/call` carrying `params._meta.progressToken` streams progress while it executes, plain
//! requests keep their JSON reply, `sace-server proxy` relays the progress to stdout as it
//! arrives, and a swarm of sessions sharing one Bearer token never evicts its first session.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use bytes::Bytes;
use http::{Method, Request, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper_util::rt::TokioIo;
use sace_server::auth::{AgentClaims, Role};
use sace_server::mcp_http::{McpBackend, McpEnv, router};
use sace_server::proxy::{HttpMcpClient, ProxyConfig, proxy_lines};
use serde_json::{Value, json};
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

const REPO: &str = "swarm";
const TOKEN: &str = "t-swarm";
const RUN_DELAY: Duration = Duration::from_millis(350);
const PROGRESS_INTERVAL: Duration = Duration::from_millis(50);

/// `run_tests` sleeps [`RUN_DELAY`] (flipping `done` when it returns); everything else answers
/// at once.
#[derive(Default)]
struct SlowBackend {
    done: AtomicBool,
    runs: AtomicUsize,
}

/// The exact reply [`SlowBackend`] gives a `run_tests` call with JSON-RPC `id`.
fn run_tests_reply(id: &Value) -> Value {
    let text = json!({ "ok": true, "warnings": { "shown": [] },
                       "result": { "passed": 42, "failed": 0 } })
    .to_string();
    json!({ "jsonrpc": "2.0", "id": id,
            "result": { "content": [{ "type": "text", "text": text }] } })
}

impl McpBackend for SlowBackend {
    fn handle_jsonrpc(&self, _session_key: &str, msg: &Value) -> Option<Value> {
        let id = msg.get("id").cloned().unwrap_or(Value::Null);
        if msg.pointer("/params/name").and_then(Value::as_str) == Some("run_tests") {
            self.runs.fetch_add(1, Ordering::SeqCst);
            std::thread::sleep(RUN_DELAY);
            self.done.store(true, Ordering::SeqCst);
            return Some(run_tests_reply(&id));
        }
        Some(json!({ "jsonrpc": "2.0", "id": id, "result": {} }))
    }
}

#[derive(Clone)]
struct Env {
    backend: Arc<SlowBackend>,
}

impl McpEnv for Env {
    fn authenticate(&self, bearer_token: &str) -> Option<AgentClaims> {
        (bearer_token == TOKEN).then(|| AgentClaims {
            agent_id: "swarm-agent".to_string(),
            role: Role::Commit,
            repos: vec![REPO.to_string()],
            allow_paths: Vec::new(),
            deny_paths: Vec::new(),
            allow_protected: false,
        })
    }

    fn repo_backend(&self, repo_id: &str) -> Option<Arc<dyn McpBackend>> {
        let backend: Arc<dyn McpBackend> = self.backend.clone();
        (repo_id == REPO).then_some(backend)
    }

    fn progress_interval(&self) -> Duration {
        PROGRESS_INTERVAL
    }

    /// The slow backend answers raw canonical tools: opt out of the enforced `sgp` default.
    fn tool_profile(&self) -> sace_mcp::ToolProfile {
        sace_mcp::ToolProfile::Core
    }
}

/// Serve the MCP router on an ephemeral `127.0.0.1` port.
async fn serve() -> (SocketAddr, Arc<SlowBackend>) {
    let backend = Arc::new(SlowBackend::default());
    let app = router::<Env>().with_state(Env {
        backend: backend.clone(),
    });
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (addr, backend)
}

/// One `POST /v1/repos/{REPO}/mcp` on a fresh connection; the body is left streaming.
async fn post(
    addr: SocketAddr,
    session: Option<&str>,
    accept: &str,
    body: &Value,
) -> http::Response<Incoming> {
    let tcp = TcpStream::connect(addr).await.unwrap();
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(tcp))
        .await
        .unwrap();
    tokio::spawn(connection);
    let mut request = Request::builder()
        .method(Method::POST)
        .uri(format!("/v1/repos/{REPO}/mcp"))
        .header("host", addr.to_string())
        .header("authorization", format!("Bearer {TOKEN}"))
        .header("content-type", "application/json")
        .header("accept", accept);
    if let Some(session) = session {
        request = request.header("mcp-session-id", session);
    }
    let request = request
        .body(Full::new(Bytes::from(body.to_string())))
        .unwrap();
    sender.send_request(request).await.unwrap()
}

fn content_type(resp: &http::Response<Incoming>) -> String {
    resp.headers()
        .get("content-type")
        .map(|v| v.to_str().unwrap().to_string())
        .unwrap_or_default()
}

async fn initialize(addr: SocketAddr) -> String {
    let init = json!({
        "jsonrpc": "2.0", "id": 0, "method": "initialize",
        "params": { "protocolVersion": "2025-03-26", "capabilities": {},
                    "clientInfo": { "name": "swarm", "version": "1" } },
    });
    let resp = post(addr, None, "application/json, text/event-stream", &init).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let session = resp.headers()["mcp-session-id"]
        .to_str()
        .unwrap()
        .to_string();
    let _ = resp.into_body().collect().await.unwrap();
    session
}

fn run_tests_call(id: u64, progress_token: Option<Value>) -> Value {
    let mut params = json!({ "name": "run_tests", "arguments": { "command": "cargo test" } });
    if let Some(token) = progress_token {
        params["_meta"] = json!({ "progressToken": token });
    }
    json!({ "jsonrpc": "2.0", "id": id, "method": "tools/call", "params": params })
}

/// Pull SSE `data:` messages off `body` until it ends; also reports whether the backend was
/// still executing when the first message arrived.
async fn read_sse(body: &mut Incoming, backend: &SlowBackend) -> (Vec<Value>, bool) {
    let mut text = String::new();
    let mut messages = Vec::new();
    let mut first_while_running = None;
    while let Some(frame) = body.frame().await {
        let Ok(data) = frame.unwrap().into_data() else {
            continue;
        };
        text.push_str(std::str::from_utf8(&data).unwrap());
        while let Some(end) = text.find("\n\n") {
            let event: String = text.drain(..end + 2).collect();
            let payload: Vec<&str> = event
                .lines()
                .filter_map(|line| line.strip_prefix("data: "))
                .collect();
            if payload.is_empty() {
                continue;
            }
            first_while_running.get_or_insert_with(|| !backend.done.load(Ordering::SeqCst));
            messages.push(serde_json::from_str(&payload.join("\n")).unwrap());
        }
    }
    (messages, first_while_running.unwrap_or(false))
}

/// Every message but the last is a `notifications/progress` for `token`, with strictly
/// increasing `progress`; at least two arrive. Returns the final message.
fn assert_progress_then_final(messages: &[Value], token: &Value) -> Value {
    let (last, progress) = messages.split_last().expect("a final reply");
    assert!(
        progress.len() >= 2,
        "expected >= 2 progress events before the reply: {messages:#?}"
    );
    let mut previous = 0;
    for note in progress {
        assert_eq!(note["jsonrpc"], "2.0");
        assert_eq!(note["method"], "notifications/progress", "{note}");
        assert!(note.get("id").is_none(), "{note}");
        assert_eq!(&note["params"]["progressToken"], token, "{note}");
        let value = note["params"]["progress"].as_u64().unwrap();
        assert!(value > previous, "progress must increase: {messages:#?}");
        previous = value;
        let text = note["params"]["message"].as_str().unwrap();
        assert!(text.starts_with("run_tests running ("), "{text}");
    }
    last.clone()
}

#[tokio::test]
async fn a_progress_token_streams_progress_before_the_exact_final_reply() {
    let (addr, backend) = serve().await;
    let session = initialize(addr).await;
    let token = json!("progress-run-1");
    let resp = post(
        addr,
        Some(&session),
        "application/json, text/event-stream",
        &run_tests_call(21, Some(token.clone())),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(
        content_type(&resp).starts_with("text/event-stream"),
        "{}",
        content_type(&resp)
    );
    assert_eq!(resp.headers()["mcp-session-id"].to_str().unwrap(), session);
    let mut body = resp.into_body();
    let (messages, first_while_running) = read_sse(&mut body, &backend).await;
    assert!(
        first_while_running,
        "the first progress event must arrive while the call is still executing"
    );
    let last = assert_progress_then_final(&messages, &token);
    assert_eq!(last, run_tests_reply(&json!(21)));
    assert_eq!(backend.runs.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn requests_without_a_progress_token_keep_the_plain_json_reply() {
    let (addr, backend) = serve().await;
    let session = initialize(addr).await;
    let resp = post(
        addr,
        Some(&session),
        "application/json, text/event-stream",
        &run_tests_call(22, None),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(
        content_type(&resp).starts_with("application/json"),
        "{}",
        content_type(&resp)
    );
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let reply: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(reply, run_tests_reply(&json!(22)));
    assert!(backend.done.load(Ordering::SeqCst));
}

#[tokio::test]
async fn the_proxy_relays_progress_to_stdout_while_the_server_works() {
    let (addr, backend) = serve().await;
    let mut client = proxy_client(addr);
    let token = json!(7);
    let input = format!(
        "{}\n{}\n{}\n",
        json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize",
                "params": { "protocolVersion": "2025-03-26", "capabilities": {},
                            "clientInfo": { "name": "claude", "version": "1" } } }),
        json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
        run_tests_call(2, Some(token.clone())),
    );
    let (stdout_writer, stdout_reader) = tokio::io::duplex(64 * 1024);
    let proxy = tokio::spawn(async move {
        let mut stdout_writer = stdout_writer;
        proxy_lines(&mut client, input.as_bytes(), &mut stdout_writer).await
    });
    let mut lines = BufReader::new(stdout_reader).lines();
    let mut next_line = async || -> Value {
        let line = tokio::time::timeout(Duration::from_secs(10), lines.next_line())
            .await
            .expect("proxy output timed out")
            .unwrap()
            .expect("proxy output ended early");
        serde_json::from_str(&line).unwrap()
    };

    let init = next_line().await;
    assert_eq!(init["id"], 1);
    assert_eq!(init["result"]["protocolVersion"], "2025-03-26");

    let first = next_line().await;
    assert_eq!(first["method"], "notifications/progress", "{first}");
    assert!(
        !backend.done.load(Ordering::SeqCst),
        "the proxy must write progress while the server is still working"
    );
    let mut messages = vec![first];
    loop {
        let message = next_line().await;
        let is_final = message.get("id").is_some();
        messages.push(message);
        if is_final {
            break;
        }
    }
    let last = assert_progress_then_final(&messages, &token);
    assert_eq!(last, run_tests_reply(&json!(2)));
    proxy.await.unwrap().unwrap();
    assert_eq!(
        lines.next_line().await.unwrap(),
        None,
        "nothing follows the final reply"
    );
}

#[tokio::test]
async fn one_hundred_fifty_concurrent_sessions_for_one_agent_never_evict_the_first() {
    let (addr, _backend) = serve().await;
    let first = initialize(addr).await;
    // Bound in-flight connects below the OS listen backlog (128 on macOS); the sessions
    // themselves all stay open concurrently.
    let connects = Arc::new(tokio::sync::Semaphore::new(32));
    let mut joins = Vec::new();
    for _ in 1..150 {
        let connects = connects.clone();
        joins.push(tokio::spawn(async move {
            let _permit = connects.acquire_owned().await.unwrap();
            initialize(addr).await
        }));
    }
    let mut sessions = vec![first.clone()];
    for join in joins {
        sessions.push(join.await.unwrap());
    }
    let ping = json!({ "jsonrpc": "2.0", "id": 3, "method": "ping" });
    for session in &sessions {
        let resp = post(addr, Some(session), "application/json", &ping).await;
        assert_eq!(
            resp.status(),
            StatusCode::OK,
            "session {session} was evicted"
        );
    }
    let head = json!({ "jsonrpc": "2.0", "id": 4, "method": "tools/call",
                       "params": { "name": "head", "arguments": {} } });
    let resp = post(addr, Some(&first), "application/json", &head).await;
    assert_eq!(resp.status(), StatusCode::OK);
}

/// Serve the MCP router (with a fresh ephemeral session key) for `backend` on `listener`.
fn serve_on(listener: TcpListener, backend: Arc<SlowBackend>) -> tokio::task::JoinHandle<()> {
    let app = router::<Env>().with_state(Env { backend });
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    })
}

fn proxy_client(addr: SocketAddr) -> HttpMcpClient {
    HttpMcpClient::new(&ProxyConfig {
        endpoint_url: format!("http://{addr}/v1/repos/{REPO}/mcp"),
        bearer_token: TOKEN.to_string(),
        ca_pem: None,
        max_retries: 0,
    })
    .unwrap()
}

fn client_initialize(id: u64) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "method": "initialize",
            "params": { "protocolVersion": "2025-03-26", "capabilities": {},
                        "clientInfo": { "name": "claude", "version": "1" } } })
}

#[tokio::test]
async fn the_proxy_reinitializes_transparently_after_a_restart_with_a_new_session_key() {
    use tokio::io::AsyncWriteExt as _;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let backend = Arc::new(SlowBackend::default());
    let first_server = serve_on(listener, backend.clone());
    let stale_session = initialize(addr).await;

    let mut client = proxy_client(addr);
    let (mut stdin_writer, stdin_reader) = tokio::io::duplex(64 * 1024);
    let (stdout_writer, stdout_reader) = tokio::io::duplex(64 * 1024);
    let proxy = tokio::spawn(async move {
        let mut stdout_writer = stdout_writer;
        proxy_lines(
            &mut client,
            BufReader::new(stdin_reader),
            &mut stdout_writer,
        )
        .await
    });
    let mut lines = BufReader::new(stdout_reader).lines();
    let mut next_line = async || -> Value {
        let line = tokio::time::timeout(Duration::from_secs(10), lines.next_line())
            .await
            .expect("proxy output timed out")
            .unwrap()
            .expect("proxy output ended early");
        serde_json::from_str(&line).unwrap()
    };

    let handshake = format!(
        "{}\n{}\n",
        client_initialize(1),
        json!({ "jsonrpc": "2.0", "method": "notifications/initialized" })
    );
    stdin_writer.write_all(handshake.as_bytes()).await.unwrap();
    let init = next_line().await;
    assert_eq!(init["id"], 1);
    assert_eq!(init["result"]["serverInfo"]["name"], "sace-server");

    // Restart the server on the same address: the new router signs sessions with a new key.
    first_server.abort();
    let _ = first_server.await;
    let listener = TcpListener::bind(addr).await.unwrap();
    let _second_server = serve_on(listener, backend.clone());
    let resp = post(
        addr,
        Some(&stale_session),
        "application/json",
        &run_tests_call(9, None),
    )
    .await;
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let stale: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(
        stale["error"]["code"],
        sace_server::mcp_http::rpc_code::SESSION_NOT_FOUND,
        "{stale}"
    );

    stdin_writer
        .write_all(format!("{}\n", run_tests_call(3, None)).as_bytes())
        .await
        .unwrap();
    assert_eq!(
        next_line().await,
        run_tests_reply(&json!(3)),
        "the call succeeds through the proxy after the restart"
    );
    drop(stdin_writer);
    proxy.await.unwrap().unwrap();
    assert_eq!(lines.next_line().await.unwrap(), None);
    assert_eq!(backend.runs.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn the_call_deadline_restarts_on_progress_and_fails_a_silent_call() {
    let deadline = Duration::from_millis(200);
    assert!(RUN_DELAY > deadline && PROGRESS_INTERVAL < deadline / 2);
    let (addr, backend) = serve().await;
    let mut client = proxy_client(addr);
    let input = format!(
        "{}\n{}\n{}\n{}\n",
        client_initialize(1),
        json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
        run_tests_call(2, Some(json!("p"))),
        run_tests_call(3, None),
    );
    let mut output = Vec::new();
    tokio::time::timeout(
        Duration::from_secs(10),
        sace_server::proxy::proxy_lines_with(
            &mut client,
            input.as_bytes(),
            &mut output,
            Some(deadline),
        ),
    )
    .await
    .expect("the proxy must not hang")
    .unwrap();

    let messages: Vec<Value> = std::str::from_utf8(&output)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let finals: Vec<&Value> = messages.iter().filter(|m| m.get("id").is_some()).collect();
    assert_eq!(finals.len(), 3, "{messages:#?}");
    assert_eq!(finals[0]["id"], 1);
    // The two calls now overlap. Match each final response to its request ID.
    let streamed = finals.iter().find(|reply| reply["id"] == 2).unwrap();
    let silent = finals.iter().find(|reply| reply["id"] == 3).unwrap();
    assert_eq!(
        **streamed,
        run_tests_reply(&json!(2)),
        "progress kept restarting the deadline of the {RUN_DELAY:?} call"
    );
    assert_eq!(
        silent["error"]["code"],
        sace_server::mcp_http::rpc_code::PROXY_CALL_TIMEOUT,
        "a call without progress outlived the deadline: {silent}"
    );
    let progress = messages
        .iter()
        .filter(|m| m["method"] == "notifications/progress")
        .count();
    assert!(progress >= 2, "{messages:#?}");
    assert_eq!(backend.runs.load(Ordering::SeqCst), 2);
}
