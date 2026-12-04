//! Multi-app repository round-trip corpus.

#![allow(clippy::unwrap_used, clippy::panic)]

use axum::{Router, body::Body};
use http::{HeaderMap, Request, StatusCode};
use http_body_util::BodyExt as _;
use sace_server::{AppState, ServerConfig, auth, build_router, metrics, registry};
use serde_json::{Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::Arc,
};
use tower_service::Service as _;

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn git(root: &Path, args: &[&str]) -> Vec<u8> {
    let output = sace_host::command("git")
        .current_dir(root)
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

async fn post(
    router: &mut Router,
    token: &str,
    session: Option<&str>,
    message: Value,
) -> (StatusCode, HeaderMap, Vec<u8>) {
    let mut request = Request::post("/v1/repos/layout/mcp")
        .header("authorization", format!("Bearer {token}"))
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream");
    if let Some(session) = session {
        request = request.header("mcp-session-id", session);
    }
    let response = router
        .call(request.body(Body::from(message.to_string())).unwrap())
        .await
        .unwrap();
    let (parts, body) = response.into_parts();
    (
        parts.status,
        parts.headers,
        body.collect().await.unwrap().to_bytes().to_vec(),
    )
}

async fn tool(
    router: &mut Router,
    token: &str,
    session: &str,
    name: &str,
    arguments: Value,
) -> Value {
    let (status, _, body) = post(
        router,
        token,
        Some(session),
        json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": name, "arguments": arguments}
        }),
    )
    .await;
    let body = std::str::from_utf8(&body).unwrap();
    assert_eq!(status, StatusCode::OK, "{name}: {body}");
    let data = body
        .lines()
        .find_map(|line| line.strip_prefix("data:"))
        .map_or(body, str::trim);
    let rpc: Value = serde_json::from_str(data).unwrap();
    let envelope: Value = serde_json::from_str(
        rpc["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_else(|| panic!("{rpc}")),
    )
    .unwrap();
    assert_eq!(envelope["ok"], true, "{name}: {envelope}");
    envelope["result"].clone()
}

async fn layout_mcp(root: &Path, data: PathBuf) -> (Router, String, String) {
    let repo = registry::RepoRegistry::open(
        registry::RegistryConfig::new(data.clone()),
        Arc::new(sace_mcp::SystemClock),
    )
    .unwrap();
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../adapters/py/sace_adapter_py.py");
    repo.import_repo_with_adapters(
        "layout",
        root,
        "seed",
        vec![
            (
                "python".into(),
                vec![
                    if cfg!(windows) { "python" } else { "python3" }.into(),
                    "-B".into(),
                    script.display().to_string(),
                ],
            ),
            ("config".into(), vec!["builtin".into()]),
            ("markdown".into(), vec!["builtin".into()]),
        ],
    )
    .unwrap();
    let tokens = auth::TokenStore::new();
    let token = tokens
        .mint_token("layout-editor", auth::Role::Admin, vec!["layout".into()])
        .unwrap()
        .token;
    let mut router = build_router(AppState::new(
        ServerConfig {
            data_dir: data,
            // Raw canonical tools: opt out of the enforced default `sgp` profile.
            tool_profile: sace_mcp::ToolProfile::Core,
            ..ServerConfig::default()
        },
        Arc::new(tokens),
        Arc::new(repo),
        Arc::new(metrics::ServerMetrics::new()),
    ));
    let (status, headers, _) = post(&mut router, &token, None, json!({
        "jsonrpc": "2.0", "id": 0, "method": "initialize",
        "params": {"protocolVersion": "2025-03-26", "capabilities": {}, "clientInfo": {"name": "corpus", "version": "1"}}
    })).await;
    assert_eq!(status, StatusCode::OK);
    let session = headers["mcp-session-id"].to_str().unwrap().to_owned();
    let (status, _, _) = post(
        &mut router,
        &token,
        Some(&session),
        json!({
            "jsonrpc": "2.0", "method": "notifications/initialized"
        }),
    )
    .await;
    assert!(status.is_success());
    (router, token, session)
}

fn seed_checkout(root: &Path, files: &[(&str, &str)]) {
    for &(path, source) in files {
        let path = root.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, source).unwrap();
    }
    git(root, &["init", "-q"]);
    git(root, &["add", "--force", "."]);
    git(
        root,
        &[
            "-c",
            "user.name=Corpus Test",
            "-c",
            "user.email=corpus@example.test",
            "commit",
            "-qm",
            "seed",
        ],
    );
}

async fn commit_edit(
    router: &mut Router,
    token: &str,
    session: &str,
    path: &str,
    id: &Value,
    old: &str,
    new: &str,
) {
    let tx = tool(router, token, session, "begin_tx", json!({})).await;
    tool(
        router,
        token,
        session,
        "replace_in_symbol",
        json!({
            "tx_id": tx["tx_id"], "symbol_id": id, "old": old, "new": new
        }),
    )
    .await;
    tool(
        router,
        token,
        session,
        "commit",
        json!({
            "tx_id": tx["tx_id"], "message": format!("Edit {path}")
        }),
    )
    .await;
}

#[tokio::test]
async fn multi_app_polyglot_round_trip() {
    let scratch =
        Scratch(std::env::temp_dir().join(format!("sace-layout-polyglot-{}", std::process::id())));
    let root = scratch.0.join("checkout");
    let data = scratch.0.join("data");
    let python = "backend/api/service.py";
    let venv = "backend/api/.venv/lib/ignored.py";
    let readme = "apps/portal/README.md";
    let files = [
        (
            python,
            "def greeting():\n    return 'hello'\n\n\ndef health():\n    return 'ok'\n",
        ),
        (venv, "def virtualenv_only():\n    return True\n"),
        (
            "apps/billing/composer.json",
            "{\n  \"name\": \"example/billing\"\n}\n",
        ),
        (
            "apps/portal/composer.json",
            "{\n  \"name\": \"example/portal\"\n}\n",
        ),
        (
            "apps/billing/README.md",
            "# Billing\n\nInvoice processing.\n",
        ),
        (readme, "# Portal\n\nAccount dashboard.\n"),
    ];
    seed_checkout(&root, &files);

    let (mut router, token, session) = layout_mcp(&root, data).await;
    let session = session.as_str();

    let base = tool(&mut router, &token, session, "head", json!({})).await;
    let imported = tool(&mut router, &token, session, "list_containers", json!({})).await;
    let containers = imported["containers"].as_array().unwrap();
    assert_eq!(containers.len(), files.len() - 1, "{imported}");
    let mut untouched = Vec::new();
    let mut staged_edits = Vec::new();
    let edits = [
        (python, "greeting", "'hello'", "'welcome'"),
        (
            readme,
            "Portal",
            "Account dashboard.",
            "Customer dashboard.",
        ),
    ];
    for (path, _) in files {
        if path == venv {
            assert!(
                containers.iter().all(|entry| entry["path"] != venv),
                "{imported}"
            );
            continue;
        }
        let outline = tool(
            &mut router,
            &token,
            session,
            "read_container",
            json!({"path": path}),
        )
        .await;
        let symbols = outline["outline"].as_array().unwrap();
        assert!(!symbols.is_empty(), "{outline}");
        for symbol in symbols {
            let id = &symbol["symbol_id"];
            if let Some((_, _, old, new)) = edits
                .iter()
                .find(|(edited, name, _, _)| *edited == path && symbol["name"] == *name)
            {
                staged_edits.push((path, id.clone(), *old, *new));
            } else {
                let before = tool(
                    &mut router,
                    &token,
                    session,
                    "read_symbol",
                    json!({"symbol_id": id}),
                )
                .await;
                untouched.push((id.clone(), before["symbol"].clone()));
            }
        }
    }
    assert_eq!(staged_edits.len(), edits.len());
    for (path, id, old, new) in staged_edits {
        commit_edit(&mut router, &token, session, path, &id, old, new).await;
    }
    for (id, expected) in untouched {
        let current = tool(
            &mut router,
            &token,
            session,
            "read_symbol",
            json!({"symbol_id": id}),
        )
        .await;
        assert_eq!(current["symbol"], expected, "{id}");
    }

    assert_export(&mut router, &token, session, &root, &base, &files, &edits).await;
}

async fn assert_export(
    router: &mut Router,
    token: &str,
    session: &str,
    root: &Path,
    base: &Value,
    files: &[(&str, &str)],
    edits: &[(&str, &str, &str, &str); 2],
) {
    let diff_args = ["diff", "--no-ext-diff", "--no-color", "HEAD", "--"];
    for &(path, _, old, new) in edits {
        let source = fs::read_to_string(root.join(path)).unwrap();
        fs::write(root.join(path), source.replace(old, new)).unwrap();
    }
    let expected_diff = git(root, &diff_args);
    for &(path, source) in files {
        fs::write(root.join(path), source).unwrap();
    }
    let result = tool(
        router,
        token,
        session,
        "export_git",
        json!({
            "out_dir": root, "surgical": true, "base_ref": base["commit_id"]
        }),
    )
    .await;
    let mut written = result["files_written"].as_array().unwrap().clone();
    written.sort_by(|left, right| left.as_str().cmp(&right.as_str()));
    let mut expected_paths = edits.map(|(path, _, _, _)| json!(path));
    expected_paths.sort_by(|left, right| left.as_str().cmp(&right.as_str()));
    assert_eq!(written, expected_paths, "{result}");
    assert_eq!(git(root, &diff_args), expected_diff);
    for &(path, source) in files {
        if edits.iter().all(|(edited, _, _, _)| *edited != path) {
            assert_eq!(
                fs::read(root.join(path)).unwrap(),
                source.as_bytes(),
                "{path}"
            );
        }
    }
}
