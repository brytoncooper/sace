//! Real HTTP / MCP stack integration test for the 3-lane `LaneScheduler` admission gate
//! (issue #101).
#![allow(clippy::unwrap_used, clippy::expect_used)]

use axum::Router;
use axum::body::Body;
use axum::http::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE};
use axum::http::{Method, Request};
use http_body_util::BodyExt as _;
use sace_engine::{Clock, SimClock};
use sace_server::auth::{Role, TokenStore};
use sace_server::mcp_http::SESSION_HEADER;
use sace_server::metrics::ServerMetrics;
use sace_server::registry::{RegistryConfig, RepoRegistry};
use sace_server::scheduler::{COMPILE_WEIGHT_MB, JobLane, LaneScheduler, TestClass};
use sace_server::{AppState, ServerConfig, build_router};
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use tower::ServiceExt as _;

const GATE_REPO: &str = "lanes";

struct McpReply {
    status: u16,
    session_id: Option<String>,
    body: Value,
}

impl McpReply {
    fn tool(&self) -> Option<Value> {
        let text = self
            .body
            .get("result")?
            .get("content")?
            .get(0)?
            .get("text")?
            .as_str()?;
        serde_json::from_str(text).ok()
    }

    fn tool_ok(&self) -> bool {
        self.tool()
            .and_then(|t| t.get("ok").and_then(Value::as_bool))
            .unwrap_or(false)
    }
}

async fn post_mcp(router: &Router, token: &str, session: Option<&str>, body: &Value) -> McpReply {
    let mut builder = Request::builder()
        .method(Method::POST)
        .uri(format!("/v1/repos/{GATE_REPO}/mcp"))
        .header(CONTENT_TYPE, "application/json")
        .header(ACCEPT, "application/json")
        .header(AUTHORIZATION, format!("Bearer {token}"));
    if let Some(session_id) = session {
        builder = builder.header(SESSION_HEADER, session_id);
    }
    let request = builder
        .body(Body::from(body.to_string()))
        .expect("valid request");
    let response = router
        .clone()
        .oneshot(request)
        .await
        .expect("router oneshot");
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
        .expect("collect body")
        .to_bytes();
    let body = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).expect("json body")
    };
    McpReply {
        status,
        session_id,
        body,
    }
}

async fn gate_session(router: &Router, token: &str) -> String {
    let body = json!({
        "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": { "protocolVersion": "2025-03-26", "capabilities": {},
                    "clientInfo": { "name": "lanes", "version": "1" } },
    });
    let reply = post_mcp(router, token, None, &body).await;
    assert_eq!(reply.status, 200, "initialize: {}", reply.body);
    reply
        .session_id
        .expect("initialize mints an Mcp-Session-Id")
}

async fn gate_call(
    router: &Router,
    token: &str,
    session: &str,
    tool: &str,
    args: &Value,
) -> McpReply {
    let body = json!({
        "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": { "name": tool, "arguments": args },
    });
    post_mcp(router, token, Some(session), &body).await
}

fn assert_429(reply: &McpReply, lane: &str) -> Value {
    assert_eq!(reply.status, 429, "{lane}: {}", reply.body);
    assert_eq!(reply.body["error"]["code"], -32029, "{}", reply.body);
    let data = reply.body["error"]["data"].clone();
    assert_eq!(data["lane"], lane, "{data}");
    let retry = data["retry_after_secs"].as_u64().unwrap_or(0);
    assert!(retry >= 1, "{data}");
    data
}

/// The REAL HTTP / MCP stack (`build_router` over a `RepoRegistry` whose
/// `RegistryConfig::scheduler` binds): with both heavy lanes saturated, `begin_tx` and reads are
/// still served, `run_tests` / `preview_tx` / `commit` are refused at once with `429` +
/// `retry_after_secs` (the tx stays open, nothing is reserved), and the same tx is admitted
/// again once capacity returns.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn server_scheduler_lanes_http_gate_refuses_heavy_and_serves_fast() {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let seq = NEXT.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("sace-lanes-gate-{}-{seq}", std::process::id()));
    let (data, root) = (dir.join("data"), dir.join("src"));
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("a.txt"), "original\n").unwrap();
    let clock: Arc<dyn Clock> = Arc::new(SimClock::new(1_700_000_000_000));
    let adapters = vec![("text".to_string(), vec!["builtin".to_string()])];
    RepoRegistry::open(RegistryConfig::new(data.clone()), Arc::clone(&clock))
        .unwrap()
        .import_repo_with_adapters(GATE_REPO, &root, "seed", adapters)
        .unwrap();

    let scheduler = Arc::new(LaneScheduler::new(2 * COMPILE_WEIGHT_MB + 1024, 2));
    let mut config = RegistryConfig::new(data.clone());
    config.compiler.max_workers = 1;
    config.scheduler = Arc::clone(&scheduler);
    let registry = Arc::new(RepoRegistry::open(config, clock).unwrap());
    let tokens = Arc::new(TokenStore::new());
    let token = tokens
        .mint_token("agent", Role::Commit, vec![GATE_REPO.to_string()])
        .unwrap()
        .token;
    let server = ServerConfig {
        data_dir: data,
        rate_limit_per_sec: 0,
        // Raw canonical tools: opt out of the enforced default `sgp` profile.
        tool_profile: sace_mcp::ToolProfile::Core,
        ..ServerConfig::default()
    };
    let metrics = Arc::new(ServerMetrics::new());
    let state = AppState::new(server, tokens, registry, metrics);
    let router = build_router(state);
    let session = gate_session(&router, &token).await;

    let begun = gate_call(&router, &token, &session, "begin_tx", &json!({})).await;
    assert!(begun.tool_ok(), "{}", begun.body);
    let begun = begun.tool().unwrap();
    let tx = begun["result"]["tx_id"].as_u64().unwrap();

    // Saturate both heavy lanes out of band: both Compile slots busy, the budget exactly full.
    let mut held = vec![
        scheduler.try_admit_compile().unwrap(),
        scheduler.try_admit_compile().unwrap(),
    ];
    for _ in 0..4 {
        held.push(scheduler.try_admit_test(TestClass::Light).unwrap());
    }
    let saturated = scheduler.snapshot();
    assert_eq!(saturated.used_mb, saturated.static_budget_mb);
    assert_eq!(saturated.free_compile_slots, 0);

    // FastAst: reads and a new tx are served at 100% saturation.
    let read = gate_call(
        &router,
        &token,
        &session,
        "read_container",
        &json!({ "path": "a.txt" }),
    )
    .await;
    assert!(read.tool_ok(), "{}", read.body);
    let second = gate_call(&router, &token, &session, "begin_tx", &json!({})).await;
    assert!(second.tool_ok(), "{}", second.body);

    // Heavy lanes: refused at once, nothing reserved, the tx stays open.
    let test = assert_429(
        &gate_call(
            &router,
            &token,
            &session,
            "run_tests",
            &json!({ "command": "true" }),
        )
        .await,
        "test",
    );
    assert!(test.get("tx_id").is_none(), "{test}");
    let preview = assert_429(
        &gate_call(
            &router,
            &token,
            &session,
            "preview_tx",
            &json!({ "tx_id": tx }),
        )
        .await,
        "compile",
    );
    assert_eq!(preview["tx_id"], tx);
    assert_eq!(preview["tx_alive"], true);
    let commit = gate_call(
        &router,
        &token,
        &session,
        "commit",
        &json!({ "tx_id": tx, "message": "m" }),
    )
    .await;
    assert_429(&commit, "compile");
    assert_eq!(scheduler.snapshot(), saturated, "a 429 reserves nothing");
    assert_eq!(scheduler.rejected_total(JobLane::FastAst), 0);
    assert!(scheduler.rejected_total(JobLane::Compile) >= 2);
    assert!(scheduler.rejected_total(JobLane::Test) >= 1);

    // Capacity returns: the same (still open) tx is admitted and every permit drains.
    drop(held);
    let preview = gate_call(
        &router,
        &token,
        &session,
        "preview_tx",
        &json!({ "tx_id": tx }),
    )
    .await;
    assert_eq!(preview.status, 200, "{}", preview.body);
    assert!(preview.body.get("error").is_none(), "{}", preview.body);
    let snap = scheduler.snapshot();
    assert!(snap.is_drained(), "{snap:?}");
    assert_eq!(snap.fast_active, 0);
    let _ = std::fs::remove_dir_all(&dir);
}
