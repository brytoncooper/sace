//! `sace-server proxy --auto-repo` (#293): the MCP config carries no secret, the registered
//! checkout containing `--cwd` is discovered from the local daemon, its project token is used,
//! every diagnostic goes to stderr, and stdout carries only JSON-RPC frames.

use axum::Json;
use axum::Router;
use axum::extract::RawQuery;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use serde_json::{Value, json};
use std::io::Write as _;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};
use std::sync::{Arc, Mutex};

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

/// `(authorization, query)` of every MCP request the stub daemon received.
type Seen = Arc<Mutex<Vec<(String, String)>>>;

/// A scratch `SACE_HOME` with an admin token, a project token for `demo`, and its checkout.
fn scratch(tag: &str) -> std::io::Result<(PathBuf, PathBuf)> {
    let home = std::env::temp_dir().join(format!("sace-proxy-auto-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    let checkout = home.join("checkout");
    std::fs::create_dir_all(checkout.join("src"))?;
    std::fs::create_dir_all(home.join("projects"))?;
    std::fs::write(home.join("local-admin.token"), "admin-tok")?;
    std::fs::write(home.join("projects").join("demo.token"), "project-tok\n")?;
    Ok((home, checkout.canonicalize()?))
}

/// A stub local daemon: `GET /v1/repos` lists `demo` at `checkout`, and its MCP endpoint
/// answers `initialize` and accepts notifications.
async fn stub_daemon(checkout: &Path, seen: Seen) -> std::io::Result<SocketAddr> {
    let listing = json!({ "repos": [{ "repo_id": "demo", "repo_root": checkout }] });
    let app = Router::new()
        .route(
            "/v1/repos",
            get(move || {
                let listing = listing.clone();
                async move { Json(listing) }
            }),
        )
        .route(
            "/v1/repos/demo/mcp",
            post(
                move |headers: HeaderMap, RawQuery(query): RawQuery, Json(message): Json<Value>| {
                    let seen = Arc::clone(&seen);
                    async move { mcp_reply(&headers, query, &message, &seen) }
                },
            ),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    tokio::spawn(async move { axum::serve(listener, app).await });
    Ok(addr)
}

fn mcp_reply(headers: &HeaderMap, query: Option<String>, message: &Value, seen: &Seen) -> Response {
    let auth = headers
        .get("authorization")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_string();
    if let Ok(mut seen) = seen.lock() {
        seen.push((auth, query.unwrap_or_default()));
    }
    let Some(id) = message.get("id").cloned() else {
        return StatusCode::ACCEPTED.into_response();
    };
    let reply = json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": {
            "protocolVersion": "2025-03-26",
            "capabilities": {},
            "serverInfo": { "name": "stub-daemon", "version": "0.0.0" },
        },
    });
    ([("mcp-session-id", "sess-auto")], Json(reply)).into_response()
}

/// Run `sace-server proxy <args>` against `home` / `bind` with `stdin` as its input.
async fn run_proxy(
    home: &Path,
    bind: SocketAddr,
    args: &[&str],
    stdin: String,
) -> std::io::Result<Output> {
    let mut command = sace_host::command(env!("CARGO_BIN_EXE_sace-server"));
    command
        .arg("proxy")
        .args(args)
        .env("SACE_HOME", home)
        .env("SACE_LOCAL_BIND", bind.to_string())
        .env_remove("SACE_TOKEN")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    tokio::task::spawn_blocking(move || {
        let mut child = command.spawn()?;
        if let Some(mut input) = child.stdin.take() {
            input.write_all(stdin.as_bytes())?;
        }
        child.wait_with_output()
    })
    .await
    .map_err(std::io::Error::other)?
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn auto_repo_proxy_keeps_stdout_for_json_rpc_frames() -> TestResult {
    let (home, checkout) = scratch("ok")?;
    let seen = Seen::default();
    let bind = stub_daemon(&checkout, Arc::clone(&seen)).await?;
    let initialize = json!({
        "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": {
            "protocolVersion": "2025-03-26",
            "capabilities": {},
            "clientInfo": { "name": "e2e", "version": "0" },
        },
    });
    let initialized = json!({ "jsonrpc": "2.0", "method": "notifications/initialized" });
    let cwd = checkout.join("src");
    let cwd = cwd.to_str().ok_or("non-UTF-8 scratch path")?;
    let output = run_proxy(
        &home,
        bind,
        &["--auto-repo", "--cwd", cwd, "--profile", "sgp"],
        format!("{initialize}\n{initialized}\n"),
    )
    .await?;
    let stdout = String::from_utf8(output.stdout)?;
    let stderr = String::from_utf8(output.stderr)?;
    assert!(output.status.success(), "stderr: {stderr}");

    // stdout: JSON-RPC frames only, and the initialize reply among them.
    let frames: Vec<Value> = stdout
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(serde_json::from_str)
        .collect::<Result<_, _>>()
        .map_err(|error| format!("non-JSON on stdout ({error}): {stdout:?}"))?;
    assert!(!frames.is_empty(), "stdout: {stdout:?} stderr: {stderr}");
    for frame in &frames {
        assert_eq!(frame["jsonrpc"], "2.0", "{frame}");
    }
    assert!(
        frames
            .iter()
            .any(|frame| frame["id"] == 1 && frame["result"]["serverInfo"]["name"] == "stub-daemon"),
        "{frames:?}"
    );
    // Diagnostics went to stderr, and no token leaked anywhere.
    assert!(stderr.contains("serving repository `demo`"), "{stderr}");
    for leak in ["project-tok", "admin-tok"] {
        assert!(
            !stdout.contains(leak) && !stderr.contains(leak),
            "{leak} leaked"
        );
    }

    // The proxy used the project token and the requested profile, with no secret in its args.
    let seen = seen.lock().map_err(|_| "poisoned")?.clone();
    assert!(!seen.is_empty());
    for (auth, query) in &seen {
        assert_eq!(auth, "Bearer project-tok");
        assert_eq!(query, "profile=sgp");
    }
    let _ = std::fs::remove_dir_all(&home);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn auto_repo_proxy_explains_an_unregistered_directory_on_stderr() -> TestResult {
    let (home, checkout) = scratch("unregistered")?;
    let bind = stub_daemon(&checkout, Seen::default()).await?;
    let outside = home.to_str().ok_or("non-UTF-8 scratch path")?;
    let output = run_proxy(
        &home,
        bind,
        &["--auto-repo", "--cwd", outside],
        String::new(),
    )
    .await?;
    let stderr = String::from_utf8(output.stderr)?;
    assert!(!output.status.success());
    assert!(output.stdout.is_empty(), "stdout must stay clean");
    assert!(
        stderr.contains("run `sace up` in this repository first"),
        "{stderr}"
    );

    // The managed-proxy options are refused without --auto-repo.
    let output = run_proxy(
        &home,
        bind,
        &[
            "--url",
            "http://127.0.0.1:1/mcp",
            "--token",
            "t",
            "--repo",
            "demo",
        ],
        String::new(),
    )
    .await?;
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8(output.stderr)?.contains("--repo requires --auto-repo"));
    let _ = std::fs::remove_dir_all(&home);
    Ok(())
}
